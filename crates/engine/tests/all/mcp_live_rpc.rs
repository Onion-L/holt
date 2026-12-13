//! Opt-in smoke tests against real services. GitHub stops before account
//! authorization. The other presets run a tool on the next scripted Turn.

use super::common::{self, Fixture, ScriptedProvider, ScriptedReply};
use holt_core::ai::types::Message;
use holt_rpc::{memory_client, methods};
use serde_json::{Value, json};
use std::sync::Arc;

#[tokio::test]
#[ignore = "requests a GitHub device code with the build's public client ID"]
async fn github_starts_device_sign_in() {
    let fixture = Fixture::new();
    let client = memory_client(Arc::new(fixture.engine(&ScriptedProvider::new(vec![]))));
    let mut stream = client
        .subscribe(
            methods::CONNECT_MCP_PRESET,
            json!({"presetId":"github", "method":"device", "expectedInstallationId":null}),
        )
        .await
        .unwrap();
    assert_eq!(stream.recv().await.unwrap()["stage"], "checking");
    let event = stream.recv().await.unwrap();
    drop(stream);
    assert_eq!(event["stage"], "authorizing", "error: {}", event["code"]);
    assert_eq!(event["url"], "https://github.com/login/device");
    assert!(event["userCode"].as_str().is_some_and(|s| !s.is_empty()));
}

async fn query(id: &str, method: &str, tool: &str, arguments: Value, expected: &str) {
    let fixture = Fixture::new();
    let name = format!("mcp__{id}__{tool}");
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::tool_call("query", &name, arguments),
        ScriptedReply::text("done"),
    ]);
    let engine = Arc::new(fixture.engine(&provider));
    common::setup_chat(&engine, "live").await;
    let client = memory_client(engine.clone());
    let mut stream = client
        .subscribe(
            methods::CONNECT_MCP_PRESET,
            json!({"presetId":id, "method":method, "expectedInstallationId":null}),
        )
        .await
        .unwrap();
    let mut count = 0;
    while let Some(frame) = stream.recv_result().await.unwrap() {
        match frame["stage"].as_str() {
            Some("failed") => panic!("{id} failed: {frame}"),
            Some("succeeded") => count = frame["toolCount"].as_u64().unwrap(),
            _ => {}
        }
    }
    assert!(count > 0);
    let (_, mut sessions) = common::subscribe(&engine, "live").await;
    common::run_prompt(&engine, "live", &fixture.cwd(), "query").await;
    let approval = common::wait_for_gate(&engine, "live", "query", "pending").await;
    common::resolve_approval(&engine, &approval, json!({"kind":"allow"})).await;
    common::wait_for_session_status(&mut sessions, "live", "idle").await;
    let requests = provider.requests();
    assert!(requests[0].tool_names.contains(&name));
    let messages = &requests[1].messages;
    assert!(messages.iter().any(|m| matches!(m, Message::ToolResult(r)
        if r.tool_call_id == "query" && !r.is_error)));
    let result = common::summarize(messages)
        .into_iter()
        .find(|row| row.starts_with("toolresult:query:"))
        .unwrap();
    assert!(
        result.contains(expected),
        "{name} returned unexpected content"
    );
    eprintln!("{name} matched {expected} ({count} tools)");
}

#[tokio::test]
#[ignore = "contacts the public DeepWiki MCP server"]
async fn deepwiki_reads_react_wiki() {
    query(
        "deepwiki",
        "direct",
        "read_wiki_structure",
        json!({"repoName":"facebook/react"}),
        "Available pages for facebook/react:",
    )
    .await;
}

#[tokio::test]
#[ignore = "runs the pinned Playwright package and launches an isolated browser"]
async fn playwright_opens_local_page() {
    let page = common::serve_loopback("text/html", b"<title>Holt MCP acceptance</title>").await;
    query(
        "playwright",
        "local",
        "browser_navigate",
        json!({"url":page.base}),
        "Holt MCP acceptance",
    )
    .await;
}
