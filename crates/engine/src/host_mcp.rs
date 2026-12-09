//! Holt host MCP bridge (tech-design §3.7): the loopback Streamable-HTTP
//! MCP server an external agent reaches Holt's own tools through.
//!
//! One `holt` server per native session, on a random loopback port with
//! a random bearer token, living exactly as long as the session. The
//! tool set is the run's assembled snapshot minus the tools the native
//! agent already provides itself (read/write/edit/bash stay native —
//! never duplicated here): Holt-only tools (web, todo, ask_user,
//! background, schedule_routine, agent, workflow, submit_*…) plus the
//! user's own MCP servers proxied through the pool, already named
//! `mcp__<server>__<tool>`.
//!
//! Schemas defer like the Holt Agent's own surface: `mcp__` tools list
//! with an empty schema marked `_meta.holt.deferredSchema`, and the
//! synthetic `holt_mcp_tools` loader returns the real schema on
//! demand — the eager list stays small enough for the runtime's
//! budget, while `tools/call` still validates required fields against
//! the full schema before anything executes.
//!
//! Every call passes the [`HostCallAuthorizer`] first (the engine
//! wiring runs Holt's gate + intent journal there — the same
//! authorize → record → execute order as the Holt loop), and holds a
//! [`CallTracker`] guard for the duration so Turn quiescence can see
//! host calls in flight.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use holt_acp::schema::{HttpHeader, McpServer, McpServerHttp};
use holt_core::agent::types::AgentTool;
use holt_core::ai::types::BlockContent;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

use crate::antigravity::execute::{CallGuard, CallTracker};

/// The schema-loader tool name mounted alongside deferred tools.
pub const LOADER_TOOL: &str = "holt_mcp_tools";

/// One call about to cross the bridge, as the authorizer sees it.
#[derive(Debug, Clone)]
pub struct HostToolCallView {
    pub stable_id: String,
    pub name: String,
    pub arguments: Value,
}

/// The gate seam: authorize (and, in the engine wiring, journal the
/// intent) before a host tool executes. `Err(reason)` becomes the
/// tool's error result — the agent reads a denial, not a crash.
pub trait HostCallAuthorizer: Send + Sync + 'static {
    fn authorize<'a>(
        &'a self,
        call: HostToolCallView,
    ) -> holt_acp::BoxFuture<'a, Result<(), String>>;
}

/// Allows everything (read-only probes, tests).
#[derive(Debug, Default, Clone, Copy)]
pub struct AllowAllAuthorizer;

impl HostCallAuthorizer for AllowAllAuthorizer {
    fn authorize<'a>(
        &'a self,
        _call: HostToolCallView,
    ) -> holt_acp::BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}

pub struct HostMcpConfig {
    /// The run's tool snapshot (Holt tools + pool MCP tools).
    pub tools: Vec<AgentTool>,
    pub authorizer: Arc<dyn HostCallAuthorizer>,
    /// When set, every bridge call holds a quiescence guard.
    pub tracker: Option<Arc<CallTracker>>,
}

impl HostMcpConfig {
    pub fn new(tools: Vec<AgentTool>, authorizer: Arc<dyn HostCallAuthorizer>) -> Self {
        Self {
            tools,
            authorizer,
            tracker: None,
        }
    }
    pub fn with_tracker(mut self, tracker: Arc<CallTracker>) -> Self {
        self.tracker = Some(tracker);
        self
    }
}

struct Shared {
    tools: BTreeMap<String, AgentTool>,
    authorizer: Arc<dyn HostCallAuthorizer>,
    tracker: Option<Arc<CallTracker>>,
    calls: AtomicU64,
}

pub struct HostMcpServer {
    addr: std::net::SocketAddr,
    token: String,
    shutdown: CancellationToken,
    accept_task: Option<tokio::task::JoinHandle<()>>,
}

impl HostMcpServer {
    pub async fn start(config: HostMcpConfig) -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| format!("bind loopback MCP: {e}"))?;
        let addr = listener
            .local_addr()
            .map_err(|e| format!("loopback addr: {e}"))?;
        let token = format!("{}-{}", uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let shared = Arc::new(Shared {
            tools: config
                .tools
                .into_iter()
                .map(|t| (t.name.clone(), t))
                .collect(),
            authorizer: config.authorizer,
            tracker: config.tracker,
            calls: AtomicU64::new(0),
        });
        let shutdown = CancellationToken::new();
        let accept_task = {
            let shared = shared.clone();
            let token = token.clone();
            let shutdown = shutdown.clone();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = shutdown.cancelled() => break,
                        accepted = listener.accept() => {
                            let Ok((stream, _)) = accepted else { break };
                            let shared = shared.clone();
                            let token = token.clone();
                            let shutdown = shutdown.clone();
                            tokio::spawn(async move {
                                let _ = handle_connection(stream, shared, token, shutdown).await;
                            });
                        }
                    }
                }
            })
        };
        Ok(Self {
            addr,
            token,
            shutdown,
            accept_task: Some(accept_task),
        })
    }

    pub fn addr(&self) -> std::net::SocketAddr {
        self.addr
    }

    /// The MCP endpoint URL (path `/mcp`).
    pub fn url(&self) -> String {
        format!("http://{}/mcp", self.addr)
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    /// The ACP `mcpServers` entry for `session/new`: one `holt` HTTP
    /// server with the bearer header. Requires the runtime to have
    /// declared HTTP MCP (capability probe, task 11).
    pub fn acp_server(&self) -> McpServer {
        McpServer::Http(
            McpServerHttp::new("holt", self.url()).headers(vec![HttpHeader::new(
                "Authorization",
                format!("Bearer {}", self.token),
            )]),
        )
    }

    /// Closes the listener and aborts in-flight calls (session end).
    pub async fn stop(mut self) {
        self.shutdown.cancel();
        if let Some(task) = self.accept_task.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
        }
    }
}

fn is_deferred(name: &str) -> bool {
    name.starts_with("mcp__")
}

fn tool_list_entry(tool: &AgentTool) -> Value {
    if is_deferred(&tool.name) {
        json!({
            "name": tool.name,
            "description": tool.description,
            "inputSchema": { "type": "object", "properties": {} },
            "_meta": { "holt": { "deferredSchema": true, "loaderTool": LOADER_TOOL } },
        })
    } else {
        json!({
            "name": tool.name,
            "description": tool.description,
            "inputSchema": tool.parameters,
        })
    }
}

fn loader_entry() -> Value {
    json!({
        "name": LOADER_TOOL,
        "description": "Load the full input schema for a deferred mcp__ tool by name.",
        "inputSchema": {
            "type": "object",
            "properties": { "tool": { "type": "string" } },
            "required": ["tool"],
        },
    })
}

/// Minimal required-fields validation against the full schema. The
/// bridge never trusts the agent to have loaded the schema first.
fn validate_arguments(tool: &AgentTool, arguments: &Value) -> Result<(), String> {
    let Some(object) = arguments.as_object() else {
        return Err(format!("arguments for {} must be a JSON object", tool.name));
    };
    if let Some(required) = tool.parameters.get("required").and_then(Value::as_array) {
        for key in required.iter().filter_map(Value::as_str) {
            if !object.contains_key(key) {
                return Err(format!(
                    "missing required argument `{key}` for {}",
                    tool.name
                ));
            }
        }
    }
    Ok(())
}

struct HttpRequest {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

async fn read_request(stream: &mut TcpStream) -> Result<Option<HttpRequest>, String> {
    let mut buf = Vec::with_capacity(16 * 1024);
    let mut chunk = [0u8; 8192];
    // Read until headers complete, then the content-length body.
    let header_end = loop {
        if let Some(pos) = find_subsequence(&buf, b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 64 * 1024 {
            return Err("request headers too large".into());
        }
        match stream.read(&mut chunk).await {
            Ok(0) => return Ok(None),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) => return Err(e.to_string()),
        }
    };
    let head_text = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head_text.lines();
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or_default().to_string();
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let content_length: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if content_length > 8 * 1024 * 1024 {
        return Err("request body too large".into());
    }
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        match stream.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => body.extend_from_slice(&chunk[..n]),
            Err(e) => return Err(e.to_string()),
        }
    }
    body.truncate(content_length);
    Ok(Some(HttpRequest {
        method,
        path,
        headers,
        body,
    }))
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

async fn write_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
    extra_headers: &[(String, String)],
) -> Result<(), String> {
    let reason = match status {
        200 => "OK",
        202 => "Accepted",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Error",
    };
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in extra_headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    stream
        .write_all(head.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    stream.write_all(body).await.map_err(|e| e.to_string())?;
    stream.flush().await.map_err(|e| e.to_string())
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn rpc_result(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

async fn handle_connection(
    mut stream: TcpStream,
    shared: Arc<Shared>,
    token: String,
    shutdown: CancellationToken,
) -> Result<(), String> {
    let Some(request) = read_request(&mut stream).await? else {
        return Ok(());
    };
    // Bearer auth on every request — loopback is not a trust boundary
    // once any local process can reach the port.
    let expected = format!("Bearer {token}");
    if request.headers.get("authorization").map(|v| v.as_str()) != Some(expected.as_str()) {
        return write_response(&mut stream, 401, "application/json", b"{}", &[]).await;
    }
    if request.method == "GET" {
        // No standalone SSE stream: tools/call is request/response.
        return write_response(&mut stream, 405, "application/json", b"{}", &[]).await;
    }
    if request.method != "POST" {
        return write_response(&mut stream, 405, "application/json", b"{}", &[]).await;
    }
    let path_only = request.path.split('?').next().unwrap_or("");
    if path_only != "/mcp" {
        return write_response(&mut stream, 404, "application/json", b"{}", &[]).await;
    }

    let message: Value = match serde_json::from_slice(&request.body) {
        Ok(value) => value,
        Err(error) => {
            let body = rpc_error(Value::Null, -32700, &format!("parse error: {error}"));
            return write_response(
                &mut stream,
                200,
                "application/json",
                body.to_string().as_bytes(),
                &[],
            )
            .await;
        }
    };
    let method = message
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let id = message.get("id").cloned().unwrap_or(Value::Null);
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    let is_notification = message.get("id").is_none();

    if is_notification {
        // notifications/initialized and friends: accepted, no reply.
        return write_response(&mut stream, 202, "application/json", b"", &[]).await;
    }

    let (response, extra_headers) = dispatch(&shared, &method, id, &params, &shutdown).await;
    write_response(
        &mut stream,
        200,
        "application/json",
        response.to_string().as_bytes(),
        &extra_headers,
    )
    .await
}

async fn dispatch(
    shared: &Shared,
    method: &str,
    id: Value,
    params: &Value,
    shutdown: &CancellationToken,
) -> (Value, Vec<(String, String)>) {
    match method {
        "initialize" => {
            let requested = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or("2025-03-26");
            let version = if ["2025-03-26", "2025-06-18", "2024-11-05"].contains(&requested) {
                requested.to_string()
            } else {
                "2025-03-26".to_string()
            };
            let session_id = format!("holt-mcp-{}", uuid::Uuid::new_v4());
            (
                rpc_result(
                    id,
                    json!({
                        "protocolVersion": version,
                        "capabilities": { "tools": { "listChanged": false } },
                        "serverInfo": { "name": "holt-host-mcp", "version": env!("CARGO_PKG_VERSION") },
                    }),
                ),
                vec![("Mcp-Session-Id".into(), session_id)],
            )
        }
        "ping" => (rpc_result(id, json!({})), Vec::new()),
        "tools/list" => {
            let mut tools: Vec<Value> = shared.tools.values().map(tool_list_entry).collect();
            if shared.tools.keys().any(|name| is_deferred(name)) {
                tools.push(loader_entry());
            }
            (rpc_result(id, json!({ "tools": tools })), Vec::new())
        }
        "tools/call" => {
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let result = call_tool(shared, &name, arguments, shutdown).await;
            (rpc_result(id, result), Vec::new())
        }
        _ => (
            rpc_error(id, -32601, &format!("method not found: {method}")),
            Vec::new(),
        ),
    }
}

async fn call_tool(
    shared: &Shared,
    name: &str,
    arguments: Value,
    shutdown: &CancellationToken,
) -> Value {
    let _tracker_guard = shared
        .tracker
        .as_ref()
        .map(|tracker| CallGuard::new(tracker.clone()));

    if name == LOADER_TOOL {
        let Some(target) = arguments.get("tool").and_then(Value::as_str) else {
            return tool_error("holt_mcp_tools requires a `tool` argument");
        };
        return match shared.tools.get(target) {
            Some(tool) => tool_text(tool.parameters.to_string()),
            None => tool_error(&format!("unknown tool {target}")),
        };
    }

    let Some(tool) = shared.tools.get(name).cloned() else {
        return tool_error(&format!("unknown tool {name}"));
    };
    if let Err(error) = validate_arguments(&tool, &arguments) {
        return tool_error(&error);
    }

    let stable_id = format!("host-{}", shared.calls.fetch_add(1, Ordering::Relaxed));
    let view = HostToolCallView {
        stable_id: stable_id.clone(),
        name: name.to_string(),
        arguments: arguments.clone(),
    };
    if let Err(reason) = shared.authorizer.authorize(view).await {
        return tool_error(&format!("denied by Holt permission gate: {reason}"));
    }

    let call_cancel = shutdown.child_token();
    let executed = tokio::select! {
        _ = shutdown.cancelled() => None,
        result = (tool.execute)(&stable_id, &arguments, Some(&call_cancel), None) => Some(result),
    };
    match executed {
        None => tool_error("host MCP server is shutting down"),
        Some(Err(error)) => tool_error(&error),
        Some(Ok(result)) => {
            let texts: Vec<String> = result
                .content
                .iter()
                .filter_map(|block| match block {
                    BlockContent::Text(text) => Some(text.text.clone()),
                    other => Some(format!("{other:?}")),
                })
                .collect();
            tool_text(texts.join("\n"))
        }
    }
}

fn tool_text(text: String) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": false,
    })
}

fn tool_error(message: &str) -> Value {
    json!({
        "content": [{ "type": "text", "text": message }],
        "isError": true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use holt_core::agent::types::AgentToolResult;
    use holt_core::ai::types::TextContent;
    use std::sync::Mutex as StdMutex;
    use std::time::Instant;

    #[derive(Default)]
    struct Recording {
        order: Arc<StdMutex<Vec<String>>>,
    }

    impl HostCallAuthorizer for Recording {
        fn authorize<'a>(
            &'a self,
            call: HostToolCallView,
        ) -> holt_acp::BoxFuture<'a, Result<(), String>> {
            let order = self.order.clone();
            Box::pin(async move {
                order
                    .lock()
                    .unwrap()
                    .push(format!("authorize:{}", call.name));
                if call.name.contains("deny") {
                    return Err("user pressed deny".into());
                }
                Ok(())
            })
        }
    }

    fn tool(
        name: &str,
        description: &str,
        parameters: Value,
        result_text: &str,
        order: Arc<StdMutex<Vec<String>>>,
    ) -> AgentTool {
        let result_text = result_text.to_string();
        let label = name.to_string();
        AgentTool {
            name: name.to_string(),
            label,
            description: description.to_string(),
            parameters,
            constrained_sampling: None,
            prepare_arguments: None,
            execution_mode: None,
            execute: Arc::new(move |_id, _args, _cancel, _cb| {
                let result_text = result_text.clone();
                let order = order.clone();
                Box::pin(async move {
                    order.lock().unwrap().push(format!("execute:{result_text}"));
                    Ok(AgentToolResult {
                        content: vec![BlockContent::Text(TextContent {
                            content_type: Default::default(),
                            text: result_text.clone(),
                            text_signature: None,
                        })],
                        details: json!({}),
                        usage: None,
                        added_tool_names: None,
                        terminate: None,
                    })
                })
            }),
        }
    }

    fn fixture() -> (HostMcpConfig, Arc<StdMutex<Vec<String>>>) {
        let order = Arc::new(StdMutex::new(Vec::new()));
        let tools = vec![
            tool(
                "current_time",
                "now",
                json!({ "type": "object", "properties": {} }),
                "2026-12-10T00:00:00Z",
                order.clone(),
            ),
            tool(
                "mcp__fake__echo",
                "echo via user MCP",
                json!({
                    "type": "object",
                    "properties": { "text": { "type": "string" } },
                    "required": ["text"],
                }),
                "echoed",
                order.clone(),
            ),
            tool(
                "deny_me",
                "always denied",
                json!({ "type": "object", "properties": {} }),
                "should not run",
                order.clone(),
            ),
        ];
        let authorizer = Arc::new(Recording {
            order: order.clone(),
        });
        (HostMcpConfig::new(tools, authorizer), order)
    }

    async fn rpc(
        client: &reqwest::Client,
        url: &str,
        token: Option<&str>,
        method: &str,
        params: Value,
    ) -> (u16, Value) {
        let mut req = client.post(url).json(&json!({
            "jsonrpc": "2.0", "id": 1, "method": method, "params": params,
        }));
        if let Some(token) = token {
            req = req.header("Authorization", format!("Bearer {token}"));
        }
        let response = req.send().await.unwrap();
        let status = response.status().as_u16();
        let body = response.text().await.unwrap();
        (status, serde_json::from_str(&body).unwrap_or(Value::Null))
    }

    #[tokio::test]
    async fn bridge_auth_lists_defers_and_executes_in_order() {
        let (config, order) = fixture();
        let server = HostMcpServer::start(config).await.unwrap();
        let client = reqwest::Client::new();
        let url = server.url();
        let token = server.token().to_string();

        // No token → 401.
        let (status, _) = rpc(&client, &url, None, "initialize", json!({})).await;
        assert_eq!(status, 401);

        // Initialize echoes a supported protocol version.
        let (status, init) = rpc(
            &client,
            &url,
            Some(&token),
            "initialize",
            json!({ "protocolVersion": "2025-03-26" }),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(init["result"]["serverInfo"]["name"], "holt-host-mcp");

        // List: deferred mcp__ schema + loader, built-in real schema.
        let (_, list) = rpc(&client, &url, Some(&token), "tools/list", json!({})).await;
        let tools = list["result"]["tools"].as_array().unwrap();
        let by_name: BTreeMap<&str, &Value> = tools
            .iter()
            .map(|t| (t["name"].as_str().unwrap(), t))
            .collect();
        assert_eq!(
            by_name["mcp__fake__echo"]["_meta"]["holt"]["deferredSchema"],
            true
        );
        assert_eq!(
            by_name["mcp__fake__echo"]["inputSchema"]["properties"],
            json!({})
        );
        assert!(by_name.contains_key(LOADER_TOOL));
        assert!(by_name["current_time"]["inputSchema"].is_object());

        // Loader returns the full schema.
        let (_, loaded) = rpc(
            &client,
            &url,
            Some(&token),
            "tools/call",
            json!({ "name": LOADER_TOOL, "arguments": { "tool": "mcp__fake__echo" } }),
        )
        .await;
        let text = loaded["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("\"text\""), "full schema delivered: {text}");

        // Missing required arg is rejected before authorize/execute.
        order.lock().unwrap().clear();
        let (_, bad) = rpc(
            &client,
            &url,
            Some(&token),
            "tools/call",
            json!({ "name": "mcp__fake__echo", "arguments": {} }),
        )
        .await;
        assert_eq!(bad["result"]["isError"], true);
        assert!(
            order.lock().unwrap().is_empty(),
            "no execution on invalid args"
        );

        // Valid call: authorize strictly before execute.
        let (_, called) = rpc(
            &client,
            &url,
            Some(&token),
            "tools/call",
            json!({ "name": "mcp__fake__echo", "arguments": { "text": "hi" } }),
        )
        .await;
        assert_eq!(called["result"]["content"][0]["text"], "echoed");
        assert_eq!(
            order.lock().unwrap().as_slice(),
            [
                "authorize:mcp__fake__echo".to_string(),
                "execute:echoed".to_string()
            ]
            .as_slice()
        );

        // Denied call never executes.
        order.lock().unwrap().clear();
        let (_, denied) = rpc(
            &client,
            &url,
            Some(&token),
            "tools/call",
            json!({ "name": "deny_me", "arguments": {} }),
        )
        .await;
        assert_eq!(denied["result"]["isError"], true);
        assert_eq!(
            order.lock().unwrap().as_slice(),
            ["authorize:deny_me".to_string()].as_slice()
        );

        // ACP server entry carries name + bearer header.
        let acp = server.acp_server();
        let McpServer::Http(http) = &acp else {
            panic!("http server entry")
        };
        assert_eq!(http.name, "holt");
        assert!(http.url.ends_with("/mcp"));
        assert_eq!(http.headers[0].name, "Authorization");
        assert!(http.headers[0].value.contains(token.as_str()));

        // Stop closes the port.
        let url2 = url.clone();
        server.stop().await;
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match client.get(&url2).send().await {
                Err(_) => break,
                Ok(_) if Instant::now() > deadline => panic!("port still open after stop"),
                Ok(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
    }
}
