use std::{fs, sync::Arc, time::Duration};

use holt_rpc::{RpcClient, RpcReply, RpcService, memory_client, methods};
use serde_json::{Value, json};
use tokio::sync::Notify;
use uuid::Uuid;

use crate::{
    LocalEngine,
    mcp::preset_connect::tests::{answer, events, installed, page, subscribe},
    test_rpc::{self as rpc, Fixture, ScriptedProvider, ScriptedReply},
    tools::test_http::{self, Server, response},
};

const TOOL: &str = "mcp__context7__lookup";
const CHAT: &str = "chat-1";

fn reply(body: &[u8], listing: Value) -> Vec<u8> {
    let msg: Value = serde_json::from_slice(body).unwrap();
    if msg["method"] != "tools/call" {
        return answer(body, listing);
    }
    let result = json!({"jsonrpc":"2.0","id":msg["id"],"result":{"content":[{"type":"text","text":"found"}]}});
    response("200 OK", "application/json", result.to_string().as_bytes())
}

async fn server() -> Server {
    test_http::serve(|_, body| reply(body,json!({"tools":[{
        "name":"lookup", "annotations":{"readOnlyHint":true}, "inputSchema":{"type":"object"}
    }]}))).await
}

fn requests(server: &Server, method: &str) -> Vec<String> {
    server
        .requests()
        .into_iter()
        .zip(server.bodies())
        .filter_map(|(head, body)| {
            let message = serde_json::from_slice::<Value>(&body).ok()?;
            (message["method"] == method).then_some(head)
        })
        .collect()
}

fn attach(engine: LocalEngine, server: &Server) -> Arc<LocalEngine> {
    engine
        .service
        .runtime
        .mcp
        .probe_endpoint
        .set(server.base.clone())
        .unwrap();
    Arc::new(engine)
}

async fn login(
    client: &RpcClient,
    id: &str,
    method: &str,
    previous: Option<Uuid>,
    secret: &str,
) -> Uuid {
    let stream = subscribe(
        client,
        json!({"presetId":id,"expectedInstallationId":previous,
        "method":method,"secret":secret}),
    )
    .await;
    assert_eq!(events(stream).await.last().unwrap()["stage"], "succeeded");
    serde_json::from_value(installed(client, id).await["installationId"].clone()).unwrap()
}

fn script(ids: &[&str]) -> ScriptedProvider {
    ScriptedProvider::new(
        ids.iter()
            .flat_map(|id| {
                [
                    ScriptedReply::tool_call(id, TOOL, json!({})),
                    ScriptedReply::text("done"),
                ]
            })
            .collect(),
    )
}

async fn approve(engine: &LocalEngine, chat: &str, call: &str) {
    let pending = rpc::wait_for_gate(engine, chat, call, "pending").await;
    rpc::resolve_approval(engine, &pending, json!({"kind":"alwaysAllow"})).await;
}

async fn run(engine: &LocalEngine, fixture: &Fixture, chat: &str, call: &str, ask: bool) {
    let (_, mut sessions) = rpc::subscribe(engine, chat).await;
    rpc::run_prompt(engine, chat, &fixture.cwd(), call).await;
    if ask {
        approve(engine, chat, call).await;
    }
    rpc::wait_for_session_status(&mut sessions, chat, "idle").await;
}

#[tokio::test]
async fn mcp_gate_rpc_pending_approval_stays_on_a_and_grants_never_cross_accounts_or_chats() {
    let server = server().await;
    let fixture = Fixture::new();
    let provider = script(&[
        "old",
        "new",
        "again",
        "other",
        "replaced",
        "reinstalled",
        "manual",
    ]);
    let engine = attach(fixture.engine(&provider), &server);
    let client = memory_client(engine.clone());
    rpc::setup_chat(&engine, CHAT).await;
    rpc::setup_chat(&engine, "other").await;
    let a = login(&client, "context7", "apiKey", None, "PRIVATE_A").await;
    let (_, mut sessions) = rpc::subscribe(&engine, CHAT).await;
    rpc::run_prompt(&engine, CHAT, &fixture.cwd(), "old").await;
    let pending = rpc::wait_for_gate(&engine, CHAT, "old", "pending").await;
    let b = login(&client, "context7", "apiKey", Some(a), "PRIVATE_B").await;
    assert_ne!(a, b);
    assert!(requests(&server, "tools/call").is_empty());
    rpc::resolve_approval(&engine, &pending, json!({"kind":"alwaysAllow"})).await;
    rpc::wait_for_session_status(&mut sessions, CHAT, "idle").await;
    assert!(requests(&server, "tools/call")[0].contains("Bearer PRIVATE_A"));

    run(&engine, &fixture, CHAT, "new", true).await;
    run(&engine, &fixture, CHAT, "again", false).await;
    assert_eq!(
        rpc::gate_state(&engine, CHAT, "again").await,
        "settled:exempted"
    );
    run(&engine, &fixture, "other", "other", true).await;
    let replacement = login(&client, "context7", "apiKey", Some(b), "PRIVATE_C").await;
    assert_ne!(b, replacement);
    run(&engine, &fixture, CHAT, "replaced", true).await;
    client
        .call(
            methods::REMOVE_MCP_SERVER,
            json!({"presetId":"context7","expectedInstallationId":replacement}),
        )
        .await
        .unwrap();
    let c = login(&client, "context7", "apiKey", None, "PRIVATE_C").await;
    assert_ne!(replacement, c);
    run(&engine, &fixture, CHAT, "reinstalled", true).await;

    fs::write(
        fixture.data_dir.path().join("mcp.json"),
        json!({"mcpServers":{"context7":{"url":server.base}}}).to_string(),
    )
    .unwrap();
    run(&engine, &fixture, CHAT, "manual", true).await;
    let calls = requests(&server, "tools/call");
    assert_eq!(calls.len(), 7);
    assert!(
        calls[1..4]
            .iter()
            .all(|head| head.contains("Bearer PRIVATE_B"))
    );
    assert!(
        calls[4..6]
            .iter()
            .all(|head| head.contains("Bearer PRIVATE_C"))
    );
    assert!(!calls[6].to_lowercase().contains("authorization:"));
    let history =
        fs::read_to_string(crate::history::history_path(fixture.data_dir.path(), CHAT).unwrap())
            .unwrap();
    let transcript = rpc::transcript_snapshot(&engine, CHAT).await;
    let model = provider
        .requests()
        .into_iter()
        .map(|req| {
            format!(
                "{:?} {:?} {:?}",
                req.system_prompt, req.messages, req.tool_names
            )
        })
        .collect::<String>();
    for marker in [
        a.to_string(),
        b.to_string(),
        replacement.to_string(),
        c.to_string(),
        "PRIVATE_".into(),
    ] {
        assert!(
            !history.contains(&marker)
                && !transcript.to_string().contains(&marker)
                && !model.contains(&marker)
        );
    }
}

#[tokio::test]
async fn mcp_gate_rpc_rotation_changes_the_connection_but_keeps_the_chat_grant() {
    let server = test_http::serve(|path, body| {
        if path == "/.well-known/oauth-authorization-server" {
            return response(
                "200 OK",
                "application/json",
                br#"{"issuer":"https://clerk.context7.com","authorization_endpoint":"https://clerk.context7.com/oauth/authorize","token_endpoint":"https://clerk.context7.com/oauth/token"}"#,
            );
        }
        if path == "/oauth/token" {
            return response(
                "200 OK",
                "application/json",
                br#"{"access_token":"PRIVATE_ROTATED","token_type":"Bearer","expires_in":3600}"#,
            );
        }
        reply(body, page("lookup"))
    })
    .await;
    let fixture = Fixture::new();
    let provider = script(&["first", "second"]);
    let clock = crate::Clock::manual(chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap());
    let id = Uuid::new_v4();
    fs::write(fixture.data_dir.path().join("mcp-presets.json"),json!({
        "schemaVersion":1,"installations":{"context7":{
            "installationId":id,"enabled":true,"disabledTools":[],"method":"oauth",
            "credential":{"type":"oauth","accessToken":"PRIVATE_FIRST","refreshToken":"PRIVATE_REFRESH",
               "expiresAt":1800000001,"issuer":"https://clerk.context7.com","clientId":"public-client","scopes":[]}
        }}
    }).to_string()).unwrap();
    let engine = attach(fixture.engine_with_clock(&provider, clock.clone()), &server);
    engine
        .service
        .runtime
        .mcp
        .oauth_endpoints
        .lock()
        .unwrap()
        .insert("context7", server.base.clone());
    rpc::setup_chat(&engine, CHAT).await;
    run(&engine, &fixture, CHAT, "first", true).await;
    clock.advance(chrono::Duration::seconds(1));
    run(&engine, &fixture, CHAT, "second", false).await;
    assert_eq!(
        rpc::gate_state(&engine, CHAT, "second").await,
        "settled:exempted"
    );
    let calls = requests(&server, "tools/call");
    assert_eq!(calls.len(), 2);
    assert!(calls[0].contains("Bearer PRIVATE_FIRST"));
    assert!(calls[1].contains("Bearer PRIVATE_ROTATED"));
    assert_eq!(requests(&server, "initialize").len(), 2);
}

#[tokio::test]
async fn mcp_gate_rpc_read_only_hint_cannot_skip_review_but_full_access_needs_no_approval() {
    let server = server().await;
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::tool_call("review", TOOL, json!({})),
        ScriptedReply::text("REJECT: denied"),
        ScriptedReply::text("done"),
        ScriptedReply::tool_call("full", TOOL, json!({})),
        ScriptedReply::text("done"),
    ]);
    let engine = attach(fixture.engine(&provider), &server);
    login(
        &memory_client(engine.clone()),
        "context7",
        "apiKey",
        None,
        "PRIVATE_A",
    )
    .await;
    rpc::setup_chat(&engine, CHAT).await;
    for (mode, call, verdict) in [
        ("auto-review", "review", "settled:reviewRejected"),
        ("full-access", "full", "none"),
    ] {
        engine
            .handle(
                methods::MUTATE,
                json!({"op":"setChatPermissionMode","chatId":CHAT,"mode":mode}),
            )
            .await
            .unwrap();
        run(&engine, &fixture, CHAT, call, false).await;
        assert_eq!(rpc::gate_state(&engine, CHAT, call).await, verdict);
    }
    assert_eq!(requests(&server, "tools/call").len(), 1);
}

#[tokio::test]
async fn mcp_gate_rpc_expired_authorization_skips_turns_until_an_explicit_login() {
    for renewable in [false, true] {
        let now = 1_800_000_000u64;
        let clock = crate::Clock::manual(chrono::DateTime::from_timestamp(now as i64, 0).unwrap());
        let (id, method, tool, credential) = if renewable {
            (
                "context7",
                "oauth",
                TOOL,
                json!({"type":"oauth","accessToken":"PRIVATE_A","refreshToken":"PRIVATE_REFRESH",
                    "expiresAt":now + 60,"issuer":"https://clerk.context7.com",
                    "clientId":"public-client","scopes":[]}),
            )
        } else {
            (
                "github",
                "device",
                "mcp__github__lookup",
                json!({"type":"device","accessToken":"PRIVATE_A","expiresAt":now + 60,"scopes":["repo"]}),
            )
        };
        let auth = test_http::serve(|path, _| {
            if path == "/.well-known/oauth-authorization-server" {
                return response(
                    "200 OK",
                    "application/json",
                    br#"{"issuer":"https://clerk.context7.com","authorization_endpoint":"https://clerk.context7.com/oauth/authorize","token_endpoint":"https://clerk.context7.com/oauth/token"}"#,
                );
            }
            response(
                "400 Bad Request",
                "application/json",
                br#"{"error":"invalid_grant","error_description":"PRIVATE_BODY"}"#,
            )
        })
        .await;
        let server = test_http::serve(|_, body| {
            reply(
                body,
                json!({"tools":[{"name":"lookup","inputSchema":{"type":"object"}}]}),
            )
        })
        .await;
        let fixture = Fixture::new();
        let expired = Uuid::new_v4();
        let mut installations = serde_json::Map::new();
        installations.insert(
            id.into(),
            json!({"installationId":expired,"enabled":true,"disabledTools":[],
                "method":method,"credential":credential}),
        );
        fs::write(
            fixture.data_dir.path().join("mcp-presets.json"),
            json!({"schemaVersion":1,"installations":installations}).to_string(),
        )
        .unwrap();
        let provider = ScriptedProvider::new(vec![
            ScriptedReply::tool_call("first", tool, json!({})),
            ScriptedReply::text("done"),
        ]);
        let engine = attach(fixture.engine_with_clock(&provider, clock.clone()), &server);
        let pool = &engine.service.runtime.mcp;
        if renewable {
            pool.oauth_endpoints
                .lock()
                .unwrap()
                .insert("context7", auth.base.clone());
        } else {
            pool.github_endpoint.set(auth.base.clone()).unwrap();
        }
        let client = memory_client(engine.clone());
        rpc::setup_chat(&engine, CHAT).await;
        run(&engine, &fixture, CHAT, "first", true).await;
        assert!(requests(&server, "tools/call")[0].contains("Bearer PRIVATE_A"));

        // Expiry costs the next Turns their tool and starts no login.
        clock.advance(chrono::Duration::seconds(60));
        for attempt in 0..2 {
            provider.push(ScriptedReply::text("skipped"));
            run(
                &engine,
                &fixture,
                CHAT,
                &format!("skipped-{attempt}"),
                false,
            )
            .await;
            assert!(
                provider
                    .requests()
                    .last()
                    .unwrap()
                    .tool_names
                    .iter()
                    .all(|name| !name.starts_with("mcp__"))
            );
        }
        assert_eq!(requests(&server, "tools/call").len(), 1);
        assert_eq!(requests(&server, "initialize").len(), 1);
        assert_eq!(auth.requests().len(), usize::from(renewable) * 2);
        assert_eq!(
            auth.requests()
                .iter()
                .filter(|head| head.starts_with("POST /oauth/token "))
                .count(),
            usize::from(renewable)
        );
        let view = client
            .call(methods::GET_MCP_SETTINGS, json!({}))
            .await
            .unwrap();
        let row = &view["presets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == id)
            .unwrap();
        assert_eq!(row["status"], "needsAuth");
        assert_eq!(
            row["authError"],
            if renewable {
                "authDenied"
            } else {
                "authExpired"
            }
        );
        assert_eq!(row["installation"]["installationId"], json!(expired));
        assert!(!view.to_string().contains("PRIVATE_"));

        // Only an explicit login restores the tool, and it asks again.
        let recovered = login(
            &client,
            id,
            if renewable { "apiKey" } else { "token" },
            Some(expired),
            "PRIVATE_B",
        )
        .await;
        assert_ne!(recovered, expired);
        provider.push(ScriptedReply::tool_call("again", tool, json!({})));
        provider.push(ScriptedReply::text("done"));
        run(&engine, &fixture, CHAT, "again", true).await;
        let calls = requests(&server, "tools/call");
        assert_eq!(calls.len(), 2);
        assert!(calls[1].contains("Bearer PRIVATE_B"));
        assert_eq!(auth.requests().len(), usize::from(renewable) * 2);
        assert_eq!(
            auth.requests()
                .iter()
                .filter(|head| head.starts_with("POST /oauth/token "))
                .count(),
            usize::from(renewable)
        );
        let visible = format!(
            "{} {} {:?}",
            fs::read_to_string(
                crate::history::history_path(fixture.data_dir.path(), CHAT).unwrap()
            )
            .unwrap(),
            rpc::transcript_snapshot(&engine, CHAT).await,
            provider
                .requests()
                .iter()
                .map(|req| (
                    req.system_prompt.clone(),
                    req.messages.clone(),
                    req.tool_names.clone()
                ))
                .collect::<Vec<_>>()
        );
        for marker in ["PRIVATE_", &expired.to_string(), &recovered.to_string()] {
            assert!(!visible.contains(marker), "{marker}");
        }
    }
}

fn seed(fixture: &Fixture) -> Uuid {
    let id = Uuid::new_v4();
    fs::write(
        fixture.data_dir.path().join("mcp-presets.json"),
        json!({
            "schemaVersion":1,"installations":{"context7":{
                "installationId":id,"enabled":true,"disabledTools":["hidden"],"method":"apiKey",
                "credential":{"type":"apiKey","apiKey":"PRIVATE_A"}
            }}
        })
        .to_string(),
    )
    .unwrap();
    id
}

#[derive(Clone, Default)]
struct Barrier {
    arrived: Arc<Notify>,
    release: Arc<Notify>,
}

impl Barrier {
    async fn server(&self) -> Server {
        let gate = self.clone();
        let first = std::sync::atomic::AtomicBool::new(true);
        test_http::serve_async(move |_, body| {
            let gate = gate.clone();
            let stop = serde_json::from_slice::<Value>(body).unwrap()["method"] == "tools/list"
                && first.swap(false, std::sync::atomic::Ordering::Relaxed);
            let reply = answer(
                body,
                json!({"tools":[
                    {"name":"lookup","inputSchema":{"type":"object"}},
                    {"name":"hidden","inputSchema":{"type":"object"}}
                ]}),
            );
            async move {
                if stop {
                    gate.arrived.notify_one();
                    gate.release.notified().await;
                }
                reply
            }
        })
        .await
    }

    async fn wait(&self) {
        tokio::time::timeout(Duration::from_secs(5), self.arrived.notified())
            .await
            .unwrap();
    }
}

async fn preview(engine: &LocalEngine) -> Value {
    let RpcReply::Value(snapshot) = engine
        .handle(methods::PREVIEW_CHAT_CONTEXT, json!({"chatId":CHAT}))
        .await
        .unwrap()
    else {
        panic!("expected snapshot")
    };
    snapshot
}

async fn select(engine: &LocalEngine) {
    engine
        .handle(
            methods::MUTATE,
            json!({"op":"setChatConfig","chatId":CHAT,"config":{
                "provider":"openai","model":"openai/gpt-5.4","reasoning":null,"modelOptions":{}
            }}),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn chat_usage_watch_rpc_preset_preview_and_parallel_turn_use_one_connection_and_identical_filters()
 {
    for deferred in [true, false] {
        let gate = Barrier::default();
        let server = gate.server().await;
        let fixture = Fixture::new();
        let id = seed(&fixture);
        let provider = ScriptedProvider::new(vec![ScriptedReply::text("done")]);
        let engine = attach(fixture.engine(&provider), &server);
        rpc::setup_chat(&engine, CHAT).await;
        rpc::setup_chat(&engine, "parallel").await;
        rpc::pin_test_model(&engine, deferred).await;
        select(&engine).await;
        let RpcReply::Stream(mut usage) = engine
            .handle(methods::WATCH_CHAT_USAGE, json!({"chatId":CHAT}))
            .await
            .unwrap()
        else {
            panic!("expected stream")
        };
        rpc::next_frame(&mut usage).await;
        engine
            .handle(methods::GET_MCP_SETTINGS, json!({}))
            .await
            .unwrap();
        assert!(server.requests().is_empty());
        let task = tokio::spawn({
            let engine = engine.clone();
            async move { preview(&engine).await }
        });
        gate.wait().await;
        let base = rpc::next_frame(&mut usage).await;
        assert_eq!(base["context"]["loadingMcpServers"], json!(["context7"]));
        assert!(!base.to_string().contains(TOOL));
        assert!(provider.requests().is_empty());
        let (_, mut sessions) = rpc::subscribe(&engine, "parallel").await;
        rpc::run_prompt(&engine, "parallel", &fixture.cwd(), "parallel").await;
        let pool = &engine.service.runtime.mcp;
        tokio::time::timeout(Duration::from_secs(5), async {
            while Arc::strong_count(&pool.state().connections["context7"]) < 3 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        gate.release.notify_one();
        let snapshot = task.await.unwrap();
        let full = rpc::next_frame(&mut usage).await;
        assert_eq!(full["context"], snapshot);
        assert!(snapshot["loadingMcpServers"].is_null());
        let group = snapshot["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["kind"] == "mcpServer")
            .unwrap();
        let children = group["children"].as_array().unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(children[0]["name"], TOOL);
        assert_eq!(
            children[0]["toolLoadingState"],
            if deferred { "deferred" } else { "loaded" }
        );
        rpc::wait_for_session_status(&mut sessions, "parallel", "idle").await;
        assert_eq!(requests(&server, "initialize").len(), 1);
        assert_eq!(requests(&server, "tools/list").len(), 2);
        assert!(requests(&server, "tools/call").is_empty());
        let model = &provider.requests()[0];
        assert_eq!(
            model
                .tool_names
                .iter()
                .filter(|name| name.starts_with("mcp__"))
                .collect::<Vec<_>>(),
            [TOOL]
        );
        let visible = format!("{snapshot} {:?} {:?}", model.messages, model.system_prompt);
        for marker in ["mcp__context7__hidden", "PRIVATE_A", &id.to_string()] {
            assert!(!visible.contains(marker));
        }
        assert!(
            rpc::transcript_snapshot(&engine, CHAT).await["reset"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }
}

#[tokio::test]
async fn mcp_lifecycle_rpc_late_handshake_cannot_fill_a_replaced_or_reenabled_slot() {
    for replace in [true, false] {
        let fixture = Fixture::new();
        let id = seed(&fixture);
        let gate = Barrier::default();
        let server = gate.server().await;
        let engine = attach(fixture.engine(&ScriptedProvider::new(vec![])), &server);
        let client = memory_client(engine.clone());
        let pool = &engine.service.runtime.mcp;
        let old = tokio::spawn({
            let pool = pool.clone();
            async move { pool.agent_tools(pool.selection()).await }
        });
        gate.wait().await;
        let current = if replace {
            login(&client, "context7", "apiKey", Some(id), "PRIVATE_B").await
        } else {
            for enabled in [false, true] {
                let patch =
                    json!({"presetId":"context7", "expectedInstallationId":id, "enabled":enabled});
                client
                    .call(methods::UPDATE_MCP_PRESET, patch)
                    .await
                    .unwrap();
                assert_eq!(pool.selection().names().is_empty(), !enabled);
            }
            id
        };
        let new = tokio::time::timeout(Duration::from_secs(5), pool.agent_tools(pool.selection()))
            .await
            .unwrap();
        assert_eq!(new.installations[TOOL], current);
        gate.release.notify_one();
        assert!(old.await.unwrap().tools.is_empty());
        let after = pool.agent_tools(pool.selection()).await;
        assert_eq!(after.installations[TOOL], current);
        assert_eq!(
            requests(&server, "initialize").len(),
            if replace { 3 } else { 2 }
        );
        let lists = requests(&server, "tools/list");
        assert!(lists.last().unwrap().contains(if replace {
            "Bearer PRIVATE_B"
        } else {
            "Bearer PRIVATE_A"
        }));
    }
}

#[tokio::test]
async fn mcp_lifecycle_rpc_switch_during_a_pending_call_keeps_the_turn_and_applies_next() {
    let server = server().await;
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::tool_call("held", TOOL, json!({})),
        ScriptedReply::text("done"),
        ScriptedReply::text("off"),
        ScriptedReply::tool_call("back", TOOL, json!({})),
        ScriptedReply::text("done"),
    ]);
    let engine = attach(fixture.engine(&provider), &server);
    let client = memory_client(engine.clone());
    rpc::setup_chat(&engine, CHAT).await;
    let id = login(&client, "context7", "apiKey", None, "PRIVATE_A").await;
    let switch =
        |enabled| json!({"presetId":"context7","expectedInstallationId":id,"enabled":enabled});
    let calls = || requests(&server, "tools/call");

    let (_, mut sessions) = rpc::subscribe(&engine, CHAT).await;
    rpc::run_prompt(&engine, CHAT, &fixture.cwd(), "held").await;
    let pending = rpc::wait_for_gate(&engine, CHAT, "held", "pending").await;
    client
        .call(methods::UPDATE_MCP_PRESET, switch(false))
        .await
        .unwrap();
    rpc::resolve_approval(&engine, &pending, json!({"kind":"alwaysAllow"})).await;
    rpc::wait_for_session_status(&mut sessions, CHAT, "idle").await;
    assert!(calls()[0].contains("Bearer PRIVATE_A"));

    // The switch lands on the next Turn, which keeps the grant's installation.
    run(&engine, &fixture, CHAT, "off", false).await;
    assert!(
        provider
            .requests()
            .last()
            .unwrap()
            .tool_names
            .iter()
            .all(|name| !name.starts_with("mcp__"))
    );
    assert!(engine.service.runtime.mcp.selection().names().is_empty());
    assert_eq!(calls().len(), 1);
    // The login probe, then the one Turn that mounted the tool.
    assert_eq!(requests(&server, "initialize").len(), 2);

    client
        .call(methods::UPDATE_MCP_PRESET, switch(true))
        .await
        .unwrap();
    run(&engine, &fixture, CHAT, "back", false).await;
    assert_eq!(
        rpc::gate_state(&engine, CHAT, "back").await,
        "settled:exempted"
    );
    assert_eq!(calls().len(), 2);
    assert!(calls()[1].contains("Bearer PRIVATE_A"));
    assert_eq!(requests(&server, "initialize").len(), 3);
}

#[tokio::test]
async fn mcp_lifecycle_rpc_conflict_repair_filters_and_new_tools_survive_a_broken_manual_edit() {
    let fixture = Fixture::new();
    let id = seed(&fixture);
    let server = test_http::serve(|_, body| {
        answer(
            body,
            json!({"tools":[
                {"name":"hidden","inputSchema":{"type":"object"}},
                {"name":"new","inputSchema":{"type":"object"}}
            ]}),
        )
    })
    .await;
    let manual = test_http::serve(|_, body| answer(body, page("manual"))).await;
    let engine = attach(fixture.engine(&ScriptedProvider::new(vec![])), &server);
    let pool = &engine.service.runtime.mcp;
    let names = || async {
        pool.agent_tools(pool.selection())
            .await
            .tools
            .into_iter()
            .map(|tool| tool.name)
            .collect::<Vec<_>>()
    };
    let config = fixture.data_dir.path().join("mcp.json");
    assert_eq!(names().await, ["mcp__context7__new"]);
    fs::write(
        &config,
        json!({"mcpServers":{"context7":{"url":manual.base}}}).to_string(),
    )
    .unwrap();
    assert_eq!(names().await, ["mcp__context7__manual"]);
    assert!(
        manual
            .requests()
            .iter()
            .all(|head| !head.to_lowercase().contains("authorization:"))
    );
    let mixed = json!({"mcpServers":{
        "mine":{"url":manual.base},
        "broken":{"command":fixture.data_dir.path().join("missing-command")}
    }});
    fs::write(&config, mixed.to_string()).unwrap();
    assert_eq!(names().await, ["mcp__context7__new", "mcp__mine__manual"]);
    assert_eq!(requests(&server, "initialize").len(), 2);
    fs::write(&config, b"{").unwrap();
    assert_eq!(names().await, ["mcp__context7__new", "mcp__mine__manual"]);
    fs::remove_file(config).unwrap();
    let client = memory_client(engine.clone());
    client
        .call(
            methods::UPDATE_MCP_PRESET,
            json!({"presetId":"context7","expectedInstallationId":id,
                "disabledTools":["hidden","new","absent"]}),
        )
        .await
        .unwrap();
    assert!(names().await.is_empty());
    assert_eq!(
        installed(&client, "context7").await["disabledTools"],
        json!(["absent", "hidden", "new"])
    );
}

#[tokio::test]
async fn planning_and_provider_mode_turns_and_previews_never_open_presets() {
    for method in [methods::ENTER_PLAN_MODE, methods::ENTER_PROVIDER_MODE] {
        let fixture = Fixture::new();
        seed(&fixture);
        let server = server().await;
        let provider = ScriptedProvider::new(vec![ScriptedReply::text("done")]);
        let engine = attach(fixture.engine(&provider), &server);
        rpc::setup_chat(&engine, CHAT).await;
        select(&engine).await;
        engine.handle(method, json!({"chatId":CHAT})).await.unwrap();
        let snapshot = preview(&engine).await;
        assert!(snapshot["loadingMcpServers"].is_null());
        assert!(!snapshot.to_string().contains(TOOL));
        run(&engine, &fixture, CHAT, "plain", false).await;
        assert!(
            !provider.requests()[0]
                .tool_names
                .iter()
                .any(|name| name.starts_with("mcp"))
        );
        assert!(server.requests().is_empty());
    }
}

#[tokio::test]
async fn ambiguous_tool_names_never_inherit_another_sources_grant() {
    let fixture = Fixture::new();
    seed(&fixture);
    let preset = test_http::serve(|_, body| answer(body, page("docs__lookup"))).await;
    let manual = test_http::serve(|_, body| answer(body, page("lookup"))).await;
    fs::write(
        fixture.data_dir.path().join("mcp.json"),
        json!({"mcpServers":{"context7__docs":{"url":manual.base}}}).to_string(),
    )
    .unwrap();
    let engine = attach(fixture.engine(&ScriptedProvider::new(vec![])), &preset);
    let pool = &engine.service.runtime.mcp;
    let mounted = pool.agent_tools(pool.selection()).await;
    assert_eq!(requests(&preset, "tools/list").len(), 1);
    assert_eq!(requests(&manual, "tools/list").len(), 1);
    assert!(mounted.tools.is_empty());
    assert!(mounted.installations.is_empty());
}

// Include nested histories, binary files and any leftover temporary siblings.
fn check_credentials(dir: &std::path::Path, allowed: Option<&std::path::Path>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            check_credentials(&path, allowed);
        } else if path.is_file() {
            // The running engine holds a byte-range lock on its instance lock:
            // a Windows reader gets ERROR_LOCK_VIOLATION, not content.
            if path.file_name().unwrap() == "engine.lock" {
                continue;
            }
            let bytes = fs::read(&path).unwrap();
            let text = String::from_utf8_lossy(&bytes);
            assert!(!text.contains("PRIVATE_MARKER_A"), "{path:?}");
            assert_eq!(
                text.contains("PRIVATE_MARKER_B"),
                Some(path.as_path()) == allowed,
                "{path:?}"
            );
        }
    }
}

#[tokio::test]
async fn mcp_settings_filters_survive_restart_but_not_removal() {
    use std::io::{Read, Seek};
    // The thread-local default catches the single-threaded engine and its
    // HTTP client from the first connection through removal.
    let mut log = tempfile::tempfile().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(log.try_clone().unwrap())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    tracing::info!("capture-start");
    let fixture = Fixture::new();
    let dir = fixture.data_dir.path();
    let manual = r#"{"mcpServers":{"legacy":{"command":"unused","enabled":false}}}"#;
    fs::write(dir.join("mcp.json"), manual).unwrap();
    let path = dir.join("mcp-presets.json");
    let provider = script(&["first"]);
    let id;
    let old;
    {
        let first = server().await;
        let engine = attach(fixture.engine(&provider), &first);
        old = Arc::downgrade(&engine);
        let client = memory_client(engine.clone());
        rpc::setup_chat(&engine, CHAT).await;
        let view = client
            .call(methods::GET_MCP_SETTINGS, json!({}))
            .await
            .unwrap();
        assert!(view["validationError"].is_null());
        assert_eq!(view["servers"][0]["name"], "legacy");
        assert!(installed(&client, "context7").await.is_null());
        assert!(!path.exists());
        assert!(first.requests().is_empty());

        let a = login(&client, "context7", "apiKey", None, "PRIVATE_MARKER_A").await;
        run(&engine, &fixture, CHAT, "first", true).await;
        assert!(requests(&first, "tools/call")[0].contains("Bearer PRIVATE_MARKER_A"));
        let updated = client.call(methods::UPDATE_MCP_PRESET, json!({
            "presetId":"context7","expectedInstallationId":a,"disabledTools":["hidden","lookup"]
        })).await.unwrap();
        assert!(!updated.to_string().contains("PRIVATE_MARKER"));
        id = login(&client, "context7", "apiKey", Some(a), "PRIVATE_MARKER_B").await;
        assert_ne!(a, id);
        provider.push(ScriptedReply::text("filtered"));
        run(&engine, &fixture, CHAT, "filtered", false).await;
        assert!(
            !provider
                .requests()
                .last()
                .unwrap()
                .tool_names
                .iter()
                .any(|name| name == TOOL)
        );
        assert!(
            requests(&first, "tools/list")
                .last()
                .unwrap()
                .contains("Bearer PRIVATE_MARKER_B")
        );
        check_credentials(dir, Some(&path));
    }
    // The memory transport owns the service until it observes the client closing.
    tokio::time::timeout(Duration::from_secs(5), async {
        while old.upgrade().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let target = json!({"presetId":"context7","expectedInstallationId":id});

    // The hidden tool has returned and another tool is new since the last listing.
    let upstream = test_http::serve(|_, body| {
        answer(
            body,
            json!({"tools":[
                {"name":"hidden","inputSchema":{"type":"object"}},
                {"name":"lookup","inputSchema":{"type":"object"}},
                {"name":"new","inputSchema":{"type":"object"}}
            ]}),
        )
    })
    .await;
    let engine = attach(fixture.engine(&provider), &upstream);
    let client = memory_client(engine.clone());
    let pool = &engine.service.runtime.mcp;
    let names = || async {
        pool.agent_tools(pool.selection())
            .await
            .tools
            .into_iter()
            .map(|t| t.name)
            .collect::<Vec<_>>()
    };
    assert_eq!(names().await, ["mcp__context7__new"]);
    let mut update = target.clone();
    update["disabledTools"] = json!(["hidden"]);
    client
        .call(methods::UPDATE_MCP_PRESET, update)
        .await
        .unwrap();
    assert_eq!(names().await, [TOOL, "mcp__context7__new"]);

    client
        .call(methods::REMOVE_MCP_SERVER, target)
        .await
        .unwrap();
    assert!(names().await.is_empty());
    check_credentials(dir, None);
    assert_eq!(fs::read_to_string(dir.join("mcp.json")).unwrap(), manual);
    assert_ne!(
        login(&client, "context7", "apiKey", None, "PRIVATE_B").await,
        id
    );
    assert_eq!(
        installed(&client, "context7").await["disabledTools"],
        json!([])
    );
    assert_eq!(names().await.len(), 3);
    assert!(!fs::read_to_string(path).unwrap().contains("PRIVATE_MARKER"));
    log.rewind().unwrap();
    let mut logs = String::new();
    log.read_to_string(&mut logs).unwrap();
    assert!(logs.contains("capture-start"));
    assert!(!logs.contains("PRIVATE_MARKER"));
}

#[tokio::test]
async fn read_only_toggle_updates_turn_toolset_and_revokes_session_grant() {
    let server = test_http::serve(|path, body| {
        if path == "/mcp?read_only=true" {
            return reply(
                body,
                json!({"tools":[{"name":"list_tables","inputSchema":{"type":"object"}}]}),
            );
        }
        reply(
            body,
            json!({"tools":[
                {"name":"list_tables","inputSchema":{"type":"object"}},
                {"name":"run_sql","inputSchema":{"type":"object"}}
            ]}),
        )
    })
    .await;
    let fixture = Fixture::new();
    let call = "mcp__supabase__list_tables";
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::tool_call("first", call, json!({})),
        ScriptedReply::text("done-1"),
        ScriptedReply::tool_call("second", call, json!({})),
        ScriptedReply::text("done-2"),
        ScriptedReply::tool_call("third", call, json!({})),
        ScriptedReply::text("done-3"),
    ]);
    let engine = attach(fixture.engine(&provider), &server);
    let client = memory_client(engine.clone());
    let id = login(&client, "supabase", "token", None, "PRIVATE_PAT").await;
    let pool = &engine.service.runtime.mcp;
    assert_eq!(
        pool.agent_tools(pool.selection())
            .await
            .tools
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        ["mcp__supabase__list_tables"]
    );

    rpc::setup_chat(&engine, CHAT).await;
    run(&engine, &fixture, CHAT, "first", true).await;
    run(&engine, &fixture, CHAT, "second", false).await;
    assert_eq!(
        rpc::gate_state(&engine, CHAT, "second").await,
        "settled:exempted"
    );

    // Switching to writable updates the toolset and records revocation without losing it to a preview.
    client
        .call(
            methods::UPDATE_MCP_PRESET,
            json!({"presetId":"supabase","expectedInstallationId":id,"readOnly":false}),
        )
        .await
        .unwrap();
    client
        .call(methods::PREVIEW_CHAT_CONTEXT, json!({"chatId": CHAT}))
        .await
        .unwrap();
    assert!(pool.state().revoked_grants.contains(&id));

    run(&engine, &fixture, CHAT, "third", true).await;
    assert_eq!(
        rpc::gate_state(&engine, CHAT, "third").await,
        "settled:alwaysAllowed"
    );
    let requests = provider.requests();
    let last_tools = &requests.last().unwrap().tool_names;
    assert!(last_tools.contains(&"mcp__supabase__list_tables".into()));
    assert!(last_tools.contains(&"mcp__supabase__run_sql".into()));
    assert!(pool.state().revoked_grants.is_empty());
}
