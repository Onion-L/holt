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

async fn oauth_sign_in(id: &str, expected_host: &str) {
    let fixture = Fixture::new();
    let client = memory_client(Arc::new(fixture.engine(&ScriptedProvider::new(vec![]))));
    let mut stream = client
        .subscribe(
            methods::CONNECT_MCP_PRESET,
            json!({"presetId":id, "method":"oauth", "expectedInstallationId":null}),
        )
        .await
        .unwrap();
    assert_eq!(stream.recv().await.unwrap()["stage"], "checking");
    let event = stream.recv().await.unwrap();
    drop(stream);
    assert_eq!(
        event["stage"], "authorizing",
        "{id} error: {:?}",
        event["code"]
    );
    let url = event["url"].as_str().unwrap();
    let host = url
        .strip_prefix("https://")
        .and_then(|rest| rest.split(['/', '?', ':']).next())
        .unwrap_or("");
    assert_eq!(host, expected_host, "{id} url: {url}");
}

#[tokio::test]
#[ignore = "performs dynamic registration against live Postman OAuth server"]
async fn postman_starts_oauth_sign_in() {
    oauth_sign_in("postman", "mcp.postman.com").await;
}

#[tokio::test]
#[ignore = "performs dynamic registration against live Hugging Face OAuth server"]
async fn hugging_face_starts_oauth_sign_in() {
    oauth_sign_in("hugging-face", "huggingface.co").await;
}

#[tokio::test]
#[ignore = "performs dynamic registration against live Firecrawl OAuth server"]
async fn firecrawl_starts_oauth_sign_in() {
    oauth_sign_in("firecrawl", "www.firecrawl.dev").await;
}

#[tokio::test]
#[ignore = "performs dynamic registration against live Supabase OAuth server"]
async fn supabase_starts_oauth_sign_in() {
    oauth_sign_in("supabase", "api.supabase.com").await;
}

#[tokio::test]
#[ignore = "performs dynamic registration against live Neon OAuth server"]
async fn neon_starts_oauth_sign_in() {
    oauth_sign_in("neon", "mcp.neon.tech").await;
}

#[tokio::test]
#[ignore = "performs dynamic registration against live Sentry OAuth server"]
async fn sentry_starts_oauth_sign_in() {
    oauth_sign_in("sentry", "mcp.sentry.dev").await;
}

#[tokio::test]
#[ignore = "performs dynamic registration against live Cloudflare OAuth server"]
async fn cloudflare_starts_oauth_sign_in() {
    oauth_sign_in("cloudflare", "mcp.cloudflare.com").await;
}

#[tokio::test]
#[ignore = "performs dynamic registration against live Linear OAuth server"]
async fn linear_starts_oauth_sign_in() {
    oauth_sign_in("linear", "mcp.linear.app").await;
}

#[tokio::test]
#[ignore = "performs dynamic registration against live Notion OAuth server"]
async fn notion_starts_oauth_sign_in() {
    oauth_sign_in("notion", "mcp.notion.com").await;
}

#[tokio::test]
#[ignore = "connects to live keyless HTTP MCP presets"]
async fn keyless_direct_presets_connect() {
    let fixture = Fixture::new();
    let client = memory_client(Arc::new(fixture.engine(&ScriptedProvider::new(vec![]))));
    for id in ["grep", "openai-docs", "microsoft-learn", "aws-knowledge"] {
        let mut stream = client
            .subscribe(
                methods::CONNECT_MCP_PRESET,
                json!({"presetId":id, "method":"direct", "expectedInstallationId":null}),
            )
            .await
            .unwrap();
        let mut count = None;
        while let Some(frame) = stream.recv_result().await.unwrap() {
            match frame["stage"].as_str() {
                Some("failed") => panic!("{id} failed: {frame}"),
                Some("succeeded") => count = frame["toolCount"].as_u64(),
                _ => {}
            }
        }
        let count = count.unwrap();
        assert!(count > 0, "{id} toolCount={count}");
        eprintln!("{id} connected ({count} tools)");
    }
}

#[tokio::test]
#[ignore = "runs the pinned chrome-devtools-mcp package against local Google Chrome"]
async fn chrome_devtools_lists_pages() {
    query(
        "chrome-devtools",
        "local",
        "list_pages",
        json!({}),
        "about:blank",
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
