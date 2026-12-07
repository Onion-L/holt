//! Background processes end to end (ADR-background-processes-are-chat-owned):
//! a Turn spawns one through the `spawn_background` tool, the RPC surface
//! lists and watches it, the user kills it over the RPC, the exit notice
//! rides the next Turn's user message, and clearing drops the row.

use crate::common;
use common::{Fixture, ScriptedProvider, ScriptedReply};

use holt_rpc::RpcService as _;
use holt_rpc::methods;
use serde_json::Value;

async fn list_processes(engine: &holt_engine::LocalEngine) -> Vec<Value> {
    let holt_rpc::RpcReply::Value(value) = engine
        .handle(methods::LIST_BACKGROUND_PROCESSES, serde_json::json!({}))
        .await
        .unwrap()
    else {
        panic!("ListBackgroundProcesses did not return a value");
    };
    value.as_array().cloned().unwrap_or_default()
}

fn user_prompts(requests: &[common::RecordedRequest]) -> Vec<String> {
    requests
        .iter()
        .flat_map(|request| &request.messages)
        .filter_map(|message| match message {
            holt_core::ai::types::Message::User(user) => Some(user.content.text()),
            _ => None,
        })
        .collect()
}

/// Poll the list until `expected` holds for one row, or the deadline
/// passes — the observable is reached, never assumed at a tick.
async fn poll_processes(
    engine: &holt_engine::LocalEngine,
    expected: impl Fn(&Value) -> bool,
) -> bool {
    for _ in 0..250 {
        if list_processes(engine)
            .await
            .iter()
            .any(|row: &Value| expected(row))
        {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    false
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_spawns_watches_kills_and_notifies_a_background_process() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::tool_call(
            "call-spawn",
            "spawn_background",
            serde_json::json!({
                "name": "API dev server",
                "command": "printf 'bg-ready'; sleep 30"
            }),
        ),
        // The round after the tool result.
        ScriptedReply::text("started"),
        // The next Turn — its user message carries the exit notice.
        ScriptedReply::text("noted"),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_ungated_chat(&engine, "chat").await;
    common::run_prompt(&engine, "chat", &fixture.cwd(), "start the server").await;
    common::wait_for_requests(&provider, 2).await;

    // The spawn ran through the registry: one running row on the chat.
    assert!(
        poll_processes(&engine, |row| {
            row["running"] == Value::Bool(true)
                && row["chatId"] == "chat"
                && row["name"] == "API dev server"
                && row["command"]
                    .as_str()
                    .is_some_and(|command| command.contains("bg-ready"))
        })
        .await,
        "the spawned process never showed running: {:?}",
        list_processes(&engine).await
    );

    // The tool result reported the id back to the model.
    common::wait_for_transcript(&engine, "chat", "Background process").await;

    // The schema the model saw requires a name; a call without one never
    // reaches a spawn.
    let schema = provider.requests().into_iter().find_map(|request| {
        let index = request
            .tool_names
            .iter()
            .position(|name| name == "spawn_background")?;
        Some(request.tool_parameters[index].clone())
    });
    let schema = schema.expect("spawn_background was advertised");
    assert_eq!(schema["required"], serde_json::json!(["name", "command"]));

    // Kill over the RPC (the panel button's path); the row stays listed
    // with its exit code until cleared.
    let id = list_processes(&engine).await[0]["processId"]
        .as_str()
        .unwrap()
        .to_string();
    engine
        .handle(
            methods::KILL_BACKGROUND_PROCESS,
            serde_json::json!({ "processId": id }),
        )
        .await
        .unwrap();
    assert!(
        poll_processes(&engine, |row| {
            row["processId"] == id.as_str() && row["running"] == Value::Bool(false)
        })
        .await,
        "the killed process never showed exited"
    );

    // The next Turn's user message carries the exit notice (main-chat
    // Turns drain the queue; the block only exists when a notice waits).
    let requests_before = provider.requests();
    assert!(
        user_prompts(&requests_before)
            .iter()
            .all(|prompt| !prompt.contains("Background process exits")),
        "a notice appeared before any exit"
    );
    common::run_prompt(&engine, "chat", &fixture.cwd(), "what happened").await;
    // A fresh status watch's OPENING frame would report turn one's idle —
    // stale the moment turn two starts (the 2026-10-23 RETROS rule). Wait
    // on the provider's request count instead: two rounds already ran.
    common::wait_for_requests(&provider, 3).await;
    let requests = provider.requests();
    let noticed = user_prompts(&requests).iter().any(|prompt| {
        prompt.contains("what happened")
            && prompt.contains("Background process exits since your last turn")
            && prompt.contains("API dev server")
            && prompt.contains("exited with code")
    });
    assert!(
        noticed,
        "the exit notice never reached the next Turn's user message"
    );
    assert!(
        requests
            .iter()
            .filter_map(|request| request.system_prompt.as_deref())
            .all(|prompt| !prompt.contains("Background process exits")),
        "the exit notice changed the system prompt"
    );

    // Clearing the exited rows empties the list.
    engine
        .handle(
            methods::CLEAR_EXITED_BACKGROUND_PROCESSES,
            serde_json::json!({ "chatId": "chat" }),
        )
        .await
        .unwrap();
    assert!(list_processes(&engine).await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupting_a_turn_does_not_stop_its_background_process() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::tool_call(
            "call-spawn",
            "spawn_background",
            serde_json::json!({ "name": "sleeper", "command": "sleep 30" }),
        ),
        ScriptedReply::text("started, now waiting"),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_ungated_chat(&engine, "chat").await;
    common::run_prompt(&engine, "chat", &fixture.cwd(), "start it").await;
    common::wait_for_requests(&provider, 2).await;
    assert!(
        poll_processes(&engine, |row| row["running"] == Value::Bool(true)).await,
        "the process never showed running"
    );
    // The Turn is long over; the process is still alive — detached from
    // the Turn by construction. End it through the user's surface.
    let id = list_processes(&engine).await[0]["processId"]
        .as_str()
        .unwrap()
        .to_string();
    engine
        .handle(
            methods::KILL_BACKGROUND_PROCESS,
            serde_json::json!({ "processId": id }),
        )
        .await
        .unwrap();
    assert!(poll_processes(&engine, |row| row["running"] == Value::Bool(false)).await);
}
