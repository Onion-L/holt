//! End-to-end over a scripted fake agent: the connection spawns it,
//! initializes with Holt's identity, opens a session, streams updates,
//! and routes the agent's permission + fs/write callbacks back through
//! the handler before the prompt resolves.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use holt_acp::permissions::{AcpHandler, allow_response};
use holt_acp::schema::{
    PermissionOption, PermissionOptionKind, ReadTextFileRequest, ReadTextFileResponse,
    RequestPermissionResponse, SessionId, WriteTextFileRequest, WriteTextFileResponse,
};
use holt_acp::{AcpConnection, BoxFuture, ConnectOptions, InitializeOptions};

const FAKE_AGENT: &str = r##"
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def read_msg():
    line = sys.stdin.readline()
    if not line:
        sys.exit(0)
    return json.loads(line)

def reply(mid, result):
    send({"jsonrpc": "2.0", "id": mid, "result": result})

session_id = "sess-fake-1"
while True:
    msg = read_msg()
    method = msg.get("method")
    mid = msg.get("id")
    if method == "initialize":
        reply(mid, {
            "protocolVersion": 1,
            "agentCapabilities": {"loadSession": True, "promptCapabilities": {"image": True}},
            "authMethods": [{"id": "oauth-personal", "name": "OAuth personal"}],
            "agentInfo": {"name": "fake-agy", "version": "1.5.22"},
            "_meta": {"antigravity": {"systemPrompt": {"append": True}}},
        })
    elif method == "session/new":
        reply(mid, {"sessionId": session_id, "configOptions": []})
    elif method == "session/prompt":
        send({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": session_id,
            "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "working"}},
        }})
        send({"jsonrpc": "2.0", "id": "perm-1", "method": "session/request_permission", "params": {
            "sessionId": session_id,
            "toolCall": {"toolCallId": "call-1", "title": "write a file", "kind": "edit", "status": "pending"},
            "options": [
                {"kind": "allow_always", "name": "Always", "optionId": "allow-always"},
                {"kind": "allow_once", "name": "Once", "optionId": "allow-1"},
                {"kind": "reject_once", "name": "Deny", "optionId": "deny-1"},
            ],
        }})
        perm = read_msg()
        outcome = perm["result"]["outcome"]
        assert outcome.get("outcome") == "selected" and outcome.get("optionId") == "allow-1", perm
        path = msg["params"]["_meta"]["writePath"]
        send({"jsonrpc": "2.0", "id": "fs-1", "method": "fs/write_text_file", "params": {
            "sessionId": session_id, "path": path, "content": "written by agent",
        }})
        read_msg()
        send({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": session_id,
            "update": {"sessionUpdate": "tool_call_update", "toolCallId": "call-1", "status": "completed"},
        }})
        send({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": session_id,
            "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "done"}},
        }})
        reply(mid, {"stopReason": "end_turn"})
    elif method == "session/cancel":
        pass
    elif mid is not None:
        reply(mid, {})
"##;

#[derive(Default)]
struct RecordingHandler {
    calls: Arc<Mutex<Vec<String>>>,
}

impl AcpHandler for RecordingHandler {
    fn permission<'a>(
        &'a self,
        request: holt_acp::schema::RequestPermissionRequest,
    ) -> BoxFuture<'a, RequestPermissionResponse> {
        Box::pin(async move {
            self.calls.lock().unwrap().push("permission".into());
            // allow_response must pick allow_once by kind, not position:
            // the fake offers allow_always first.
            allow_response(&request, false)
        })
    }

    fn write_text_file<'a>(
        &'a self,
        request: WriteTextFileRequest,
    ) -> BoxFuture<'a, Result<WriteTextFileResponse, String>> {
        Box::pin(async move {
            self.calls.lock().unwrap().push("write".into());
            holt_acp::fs::write_text_file_atomic(
                std::path::Path::new(&request.path),
                &request.content,
            )?;
            Ok(WriteTextFileResponse::new())
        })
    }

    fn read_text_file<'a>(
        &'a self,
        _request: ReadTextFileRequest,
    ) -> BoxFuture<'a, Result<ReadTextFileResponse, String>> {
        Box::pin(async { Err("no reads in this test".into()) })
    }

    fn create_terminal<'a>(
        &'a self,
        _request: holt_acp::schema::CreateTerminalRequest,
    ) -> BoxFuture<'a, Result<holt_acp::schema::CreateTerminalResponse, String>> {
        Box::pin(async { Err("no terminals in this test".into()) })
    }
    fn terminal_output<'a>(
        &'a self,
        _request: holt_acp::schema::TerminalOutputRequest,
    ) -> BoxFuture<'a, Result<holt_acp::schema::TerminalOutputResponse, String>> {
        Box::pin(async { Err("no terminals in this test".into()) })
    }
    fn wait_for_terminal_exit<'a>(
        &'a self,
        _request: holt_acp::schema::WaitForTerminalExitRequest,
    ) -> BoxFuture<'a, Result<holt_acp::schema::WaitForTerminalExitResponse, String>> {
        Box::pin(async { Err("no terminals in this test".into()) })
    }
    fn kill_terminal<'a>(
        &'a self,
        _request: holt_acp::schema::KillTerminalRequest,
    ) -> BoxFuture<'a, Result<holt_acp::schema::KillTerminalResponse, String>> {
        Box::pin(async { Err("no terminals in this test".into()) })
    }
    fn release_terminal<'a>(
        &'a self,
        _request: holt_acp::schema::ReleaseTerminalRequest,
    ) -> BoxFuture<'a, Result<holt_acp::schema::ReleaseTerminalResponse, String>> {
        Box::pin(async { Err("no terminals in this test".into()) })
    }
    fn create_elicitation<'a>(
        &'a self,
        _request: holt_acp::schema::CreateElicitationRequest,
    ) -> BoxFuture<'a, Result<holt_acp::schema::CreateElicitationResponse, String>> {
        Box::pin(async { Err("no elicitation in this test".into()) })
    }
}

#[tokio::test]
async fn full_session_lifecycle_over_stdio() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("fake_agent.py");
    std::fs::write(&script, FAKE_AGENT).unwrap();
    let target = dir.path().join("out.txt");

    let handler = Arc::new(RecordingHandler {
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let calls = handler.calls.clone();
    let path_env = std::env::var("PATH").unwrap_or_default();
    let mut connection = AcpConnection::connect(
        ConnectOptions::new("python3", dir.path())
            .args(["-u", script.to_str().unwrap()])
            .env(BTreeMap::from([("PATH".into(), path_env)]))
            .startup_timeout(Duration::from_secs(10)),
        handler as Arc<dyn AcpHandler>,
    )
    .await
    .expect("connect spawns the fake agent");

    let init = connection
        .initialize(&InitializeOptions::full_client())
        .await
        .expect("initialize");
    assert_eq!(
        init.agent_info.as_ref().expect("agentInfo").name,
        "fake-agy"
    );
    assert!(holt_acp::meta::antigravity_append_supported(&init));
    assert!(connection.identity().unwrap().supports_load_session());
    assert!(connection.identity().unwrap().supports_image_input());

    let session = connection
        .session_new(holt_acp::SessionConfig {
            cwd: dir.path().to_path_buf(),
            ..Default::default()
        })
        .await
        .expect("session/new");
    assert_eq!(session.session_id.0.as_ref(), "sess-fake-1");

    // The fake reads the write target out of `_meta.writePath`; the
    // typed prompt wrapper has no meta channel, so drive it raw here.
    let prompt = holt_acp::schema::PromptRequest::new(
        session.session_id.clone(),
        vec![holt_acp::schema::ContentBlock::Text(
            holt_acp::schema::TextContent::new("go"),
        )],
    )
    .meta(
        serde_json::json!({ "writePath": target.to_str().unwrap() })
            .as_object()
            .unwrap()
            .clone(),
    );
    let prompt_task = {
        let cx = connection.cx().clone();
        tokio::spawn(async move { cx.send_request(prompt).block_task().await })
    };

    // Drain events until the prompt resolves and both chunks arrived.
    let session_id: SessionId = session.session_id.clone();
    let mut texts = Vec::new();
    let mut tool_updates = 0;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while texts.len() < 2 || tool_updates < 1 {
        let event = tokio::time::timeout_at(deadline, connection.next_event())
            .await
            .expect("events keep flowing")
            .expect("stream stays open until the prompt resolves");
        assert_eq!(event.session_id, session_id);
        match &event.update {
            holt_acp::schema::SessionUpdate::AgentMessageChunk(chunk) => {
                if let holt_acp::schema::ContentBlock::Text(text) = &chunk.content {
                    texts.push(text.text.clone());
                }
            }
            holt_acp::schema::SessionUpdate::ToolCallUpdate(_) => tool_updates += 1,
            other => panic!("unexpected update {other:?}"),
        }
    }
    let response = prompt_task
        .await
        .expect("prompt task")
        .expect("prompt response");
    assert_eq!(format!("{:?}", response.stop_reason), "EndTurn");

    assert_eq!(texts, vec!["working".to_string(), "done".to_string()]);
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "written by agent"
    );
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        ["permission".to_string(), "write".to_string()].as_slice(),
        "permission is decided before the write it guards"
    );

    connection.shutdown().await;
    assert!(!connection.is_alive(), "child reaped after shutdown");
}

#[test]
fn allow_response_selects_by_kind_not_position() {
    let request = holt_acp::schema::RequestPermissionRequest::new(
        SessionId::new("s1"),
        holt_acp::schema::ToolCall::new("t1", "edit a file").into(),
        vec![
            PermissionOption::new("a", "Always", PermissionOptionKind::AllowAlways),
            PermissionOption::new("o", "Once", PermissionOptionKind::AllowOnce),
        ],
    );
    let response = allow_response(&request, false);
    let holt_acp::schema::RequestPermissionOutcome::Selected(selected) = response.outcome else {
        panic!("expected a selection");
    };
    assert_eq!(selected.option_id.0.as_ref(), "o");

    let denied = allow_response(&request, true);
    let holt_acp::schema::RequestPermissionOutcome::Selected(selected) = denied.outcome else {
        panic!("auto mode still selects the once option");
    };
    assert_eq!(selected.option_id.0.as_ref(), "o");
}
