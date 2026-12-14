use std::time::Duration;

use common::{Fixture, ScriptedProvider, ScriptedReply};
use holt_core::ai::types::{Message, Usage};
use holt_rpc::{RpcReply, RpcService, methods};
use serde_json::{Value, json};

use crate::common;

/// The one-step plan every simple script here names as `s`.
fn single() -> Value {
    json!({"steps": [{"id": "s", "title": "Run"}]})
}

fn launch(id: &str, name: &str, plan: Value, script: &str, args: Value) -> ScriptedReply {
    ScriptedReply::tool_call(
        id,
        "Workflow",
        json!({"name": name, "plan": plan, "script": script, "args": args}),
    )
}

fn parts(snapshot: &Value) -> Vec<Value> {
    snapshot["reset"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|entry| entry["parts"].as_array().cloned().unwrap_or_default())
        .collect()
}

fn part(snapshot: &Value, id: &str) -> Option<Value> {
    parts(snapshot).into_iter().find(|p| p["id"] == id)
}

/// Poll the transcript until `check` holds (the run lives off the Turn, so
/// no session status marks its progress).
async fn wait_for(engine: &holt_engine::LocalEngine, check: impl Fn(&Value) -> bool) -> Value {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let snapshot = common::transcript_snapshot(engine, "chat-1").await;
            if check(&snapshot) {
                return snapshot;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("transcript reached the expected state")
}

fn last_user_text(request: &common::RecordedRequest) -> String {
    request
        .messages
        .iter()
        .rev()
        .find_map(|m| match m {
            Message::User(user) => Some(user.content.text()),
            _ => None,
        })
        .unwrap_or_default()
}

fn workflow_dirs(fixture: &Fixture) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(fixture.data_dir.path().join("subagents/chat-1/workflows"))
        .map(|dir| dir.flatten().map(|e| e.path()).collect())
        .unwrap_or_default()
}

const AUDIT: &str = "\
const found = await parallel(args.files.map(f => () => agent('Audit ' + f, { step: 'find', label: f })));
const verdict = await agent('Verify ' + found.join(','), {
  step: 'verify',
  schema: { type: 'object', properties: { verdict: { type: 'string' } }, required: ['verdict'] },
});
return { found, verdict };";

#[tokio::test]
async fn a_workflow_runs_in_the_background_and_reports_back() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![
        launch(
            "wf-1",
            "audit",
            json!({"steps": [
                {"id": "find", "title": "Find", "agents": 2},
                {"id": "verify", "title": "Verify", "after": ["find"]},
            ]}),
            AUDIT,
            json!({"files": ["a", "b"]}),
        ),
        ScriptedReply::text("Started; I'll wait for the report."),
        ScriptedReply::text("The audit came back clean."),
    ])
    .with_chat_script("Audit a", vec![ScriptedReply::text("A ok")])
    .with_chat_script("Audit b", vec![ScriptedReply::text("B ok")])
    .with_chat_script(
        "Verify A ok,B ok",
        vec![ScriptedReply::tool_call(
            "submit",
            "submit_result",
            json!({"verdict": "fine"}),
        )],
    );
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    let (_, mut sessions) = common::subscribe(&engine, "chat-1").await;
    common::run_workflow_prompt(&engine, "chat-1", &fixture.cwd(), "Audit the repo").await;

    // Parent (launch + reply), three children, then the report Turn.
    common::wait_for_requests(&provider, 6).await;
    let snapshot = wait_for(&engine, |s| {
        parts(s).iter().any(|p| p["kind"] == "workflowResult")
            && s["reset"].as_array().unwrap().last().unwrap()["status"] == "complete"
    })
    .await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;

    let requests = provider.requests();
    // Both launcher rounds had Workflow; the background report Turn must NOT.
    assert!(has_workflow_tool(&requests[0]));
    assert!(has_workflow_tool(&requests[1]));
    let report_request = requests.last().unwrap();
    asserts_no_workflow(report_request);
    assert!(has_agent_tool(report_request));
    // The launch returned at once: the parent's second round saw a
    // "started" result, not the workflow's value.
    let launched = requests[1]
        .messages
        .iter()
        .find_map(|m| match m {
            Message::ToolResult(r) if r.tool_call_id == "wf-1" => Some(r.content.clone()),
            _ => None,
        })
        .unwrap();
    assert!(format!("{launched:?}").contains("started in the background"));
    let report = last_user_text(requests.last().unwrap());
    assert!(report.starts_with("Workflow \"audit\" (run "), "{report}");
    let value: Value = serde_json::from_str(report.split_once("\n\n").unwrap().1)
        .expect("the report body is JSON");
    assert_eq!(
        value,
        json!({"found": ["A ok", "B ok"], "verdict": {"verdict": "fine"}})
    );

    // The call's chip carries the run and its plan; each agent is a display
    // chip under it, tagged with its step.
    let container = part(&snapshot, "wf-1").unwrap();
    assert_eq!(container["call"]["name"], "Workflow: audit");
    assert_eq!(
        container["call"]["input"]["plan"]["steps"][1]["after"],
        json!(["find"])
    );
    assert_eq!(container["subagentStatus"], "done");
    let ids = common::transcript_tool_ids(&snapshot);
    let at = ids.iter().position(|id| id == "wf-1").unwrap();
    assert_eq!(
        ids[at + 1..at + 4],
        ["wf-1#item-0", "wf-1#item-1", "wf-1#item-2"]
    );
    let first = part(&snapshot, "wf-1#item-0").unwrap();
    assert_eq!(first["call"]["name"], "Agent: a");
    assert_eq!(first["call"]["input"]["step"], "find");
    assert_eq!(first["subagentStatus"], "done");
    assert!(first["subagentRef"].as_str().is_some());
    let verify = part(&snapshot, "wf-1#item-2").unwrap();
    assert_eq!(verify["call"]["input"]["step"], "verify");
    let result = parts(&snapshot)
        .into_iter()
        .find(|p| p["kind"] == "workflowResult")
        .unwrap();
    assert_eq!(result["name"], "audit");
    assert_eq!(result["failed"], false);

    let dirs = workflow_dirs(&fixture);
    assert_eq!(dirs.len(), 1);
    assert!(dirs[0].join("script.js").exists());
    assert!(dirs[0].join("plan.json").exists());
    assert_eq!(
        serde_json::from_str::<Value>(
            &std::fs::read_to_string(dirs[0].join("result.json")).unwrap()
        )
        .unwrap(),
        value
    );
}

#[tokio::test]
async fn a_failed_run_reports_its_error_and_a_resume_reuses_finished_agents() {
    let fixture = Fixture::new();
    let script = "const a = await agent('Audit a', { step: 's' }); \
                  const b = await agent('Audit b', { step: 's' }); \
                  if (b === null) throw new Error('audit b failed'); return [a, b];";
    let parent_gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let provider = ScriptedProvider::new(vec![
        launch("wf-1", "pair", single(), script, Value::Null),
        ScriptedReply::gated(parent_gate.clone(), "Waiting."),
        ScriptedReply::text("report response placeholder"),
    ])
    .with_chat_script("Audit a", vec![ScriptedReply::text("A ok")])
    .with_chat_script(
        "Audit b",
        vec![
            ScriptedReply::Failed("Child provider failure".into()),
            ScriptedReply::text("B ok"),
        ],
    );
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    common::run_workflow_prompt(&engine, "chat-1", &fixture.cwd(), "Audit both").await;
    // Hold the parent Turn open while the runtime-generated id is inserted
    // into the report Turn's scripted assistant response.
    common::wait_for_requests(&provider, 2).await;
    let dirs = workflow_dirs(&fixture);
    let run_id = dirs[0].file_name().unwrap().to_string_lossy().to_string();
    provider.replace_text(
        "report response placeholder",
        &format!(
            "Workflow \"pair\" failed because Audit b failed. To resume, send:\n/workflow Resume run {run_id}"
        ),
    );
    parent_gate.notify_one();
    common::wait_for_requests(&provider, 5).await;
    wait_for(&engine, |s| {
        parts(s)
            .iter()
            .any(|p| p["kind"] == "workflowResult" && p["failed"] == true)
    })
    .await;
    let requests = provider.requests();
    let failure_report_request = requests.last().unwrap();
    asserts_no_workflow(failure_report_request);
    assert!(has_agent_tool(failure_report_request));
    let report = last_user_text(failure_report_request);
    assert!(report.contains("failed: "), "{report}");
    assert!(report.contains("audit b failed"), "{report}");
    assert!(
        report.contains(
            "The Workflow tool is intentionally unavailable in this report Turn. Do not call it."
        ),
        "{report}"
    );
    assert!(
        report.contains(&format!("/workflow Resume run {run_id}")),
        "{report}"
    );
    assert!(
        report.contains("Do not claim that the run was retried or resumed."),
        "{report}"
    );
    assert!(
        report.contains(&format!("\"name\":\"pair\",\"resume\":\"{run_id}\"")),
        "{report}"
    );
    let settled = wait_for(&engine, |s| {
        s["reset"].as_array().unwrap().last().unwrap()["status"] == "complete"
    })
    .await;
    assert!(
        !settled.to_string().contains("unknown tool"),
        "failure report must not produce an unknown-tool error: {settled}"
    );

    let assistant_text = settled["reset"]
        .as_array()
        .and_then(|entries| entries.last())
        .and_then(|entry| entry["parts"].as_array())
        .into_iter()
        .flatten()
        .filter(|part| part["kind"] == "text")
        .filter_map(|part| part["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        assistant_text.contains("Audit b failed"),
        "the final assistant response must explain the failure: {assistant_text}"
    );
    assert!(
        assistant_text.contains(&format!("/workflow Resume run {run_id}")),
        "the final assistant response must contain the real recovery command: {assistant_text}"
    );

    // Relaunch the saved plan and script via a new explicit `/workflow`: "Audit a" answers from the journal.
    provider.push(ScriptedReply::tool_call(
        "wf-2",
        "Workflow",
        json!({"name": "pair", "resume": run_id}),
    ));
    provider.push(ScriptedReply::text("Resumed."));
    provider.push(ScriptedReply::text("Both audits are in."));
    let before = provider.requests().len();
    common::run_workflow_prompt(
        &engine,
        "chat-1",
        &fixture.cwd(),
        &format!("Resume run {run_id}"),
    )
    .await;
    common::wait_for_requests(&provider, before + 4).await;
    let snapshot = wait_for(&engine, |s| {
        part(s, "wf-2").is_some_and(|p| p["subagentStatus"] == "done")
            && parts(s)
                .iter()
                .filter(|p| p["kind"] == "workflowResult")
                .count()
                == 2
    })
    .await;
    let requests = provider.requests();
    assert!(has_workflow_tool(&requests[before]));
    assert!(has_workflow_tool(&requests[before + 1]));
    let audits_of_a = requests
        .iter()
        .filter(|r| last_user_text(r) == "Audit a")
        .count();
    assert_eq!(audits_of_a, 1, "the finished agent was not run again");
    let replayed = part(&snapshot, "wf-2#item-0").unwrap();
    assert_eq!(replayed["subagentStatus"], "done");
    assert!(replayed["subagentRef"].as_str().is_some());
    wait_for_requests_exact(&provider, before + 4).await;
    let final_requests = provider.requests();
    let final_report_request = final_requests.last().unwrap();
    asserts_no_workflow(final_report_request);
    let report = last_user_text(final_report_request);
    assert!(report.contains("[\n  \"A ok\",\n  \"B ok\"\n]"), "{report}");
}

/// The count settles at `count` and stays there briefly.
async fn wait_for_requests_exact(provider: &ScriptedProvider, count: usize) {
    common::wait_for_requests(provider, count).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(provider.requests().len(), count);
}

#[tokio::test]
async fn stopping_a_run_cancels_its_agents_without_a_report() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![
        launch(
            "wf-1",
            "slow",
            single(),
            "return await agent('Take forever', { step: 's' });",
            Value::Null,
        ),
        ScriptedReply::text("Waiting."),
    ])
    .with_chat_script("Take forever", vec![ScriptedReply::Silent]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    let (_, mut sessions) = common::subscribe(&engine, "chat-1").await;
    common::run_workflow_prompt(&engine, "chat-1", &fixture.cwd(), "Go slow").await;
    common::wait_for_requests(&provider, 3).await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;

    let RpcReply::Value(reply) = engine
        .handle(
            methods::STOP_WORKFLOW,
            json!({"chatId": "chat-1", "callId": "wf-1"}),
        )
        .await
        .unwrap()
    else {
        panic!("value reply")
    };
    assert_eq!(reply["stopped"], true);
    let snapshot = wait_for(&engine, |s| {
        part(s, "wf-1").is_some_and(|p| p["subagentStatus"] == "cancelled")
    })
    .await;
    // The withdrawn agent reads cancelled too, not failed (issue #77).
    assert_eq!(
        part(&snapshot, "wf-1#item-0").unwrap()["subagentStatus"],
        "cancelled"
    );
    wait_for_requests_exact(&provider, 3).await;
    assert!(
        !parts(&common::transcript_snapshot(&engine, "chat-1").await)
            .iter()
            .any(|p| p["kind"] == "workflowResult")
    );
    // A second stop finds nothing live.
    let RpcReply::Value(reply) = engine
        .handle(
            methods::STOP_WORKFLOW,
            json!({"chatId": "chat-1", "callId": "wf-1"}),
        )
        .await
        .unwrap()
    else {
        panic!("value reply")
    };
    assert_eq!(reply["stopped"], false);
}

/// The merged background-process rows (`ListBackgroundProcesses`) as JSON.
async fn background_rows(engine: &holt_engine::LocalEngine) -> Vec<Value> {
    let RpcReply::Value(value) = engine
        .handle(methods::LIST_BACKGROUND_PROCESSES, json!({}))
        .await
        .unwrap()
    else {
        panic!("ListBackgroundProcesses did not return a value");
    };
    value.as_array().cloned().unwrap_or_default()
}

#[tokio::test]
async fn a_live_run_rides_the_background_process_list_until_it_settles() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![
        launch(
            "wf-1",
            "slow",
            json!({"steps": [
                {"id": "s", "title": "Run"},
                {"id": "after", "title": "After", "after": ["s"]},
            ]}),
            "return await agent('Take forever', { step: 's' });",
            Value::Null,
        ),
        ScriptedReply::text("Waiting."),
    ])
    .with_chat_script("Take forever", vec![ScriptedReply::Silent]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    common::run_workflow_prompt(&engine, "chat-1", &fixture.cwd(), "Go slow").await;
    common::wait_for_requests(&provider, 3).await;

    // The live run is a workflow row on the chat (issue #77): its handle is
    // the call id, and its progress names the started agent.
    let row = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let Some(row) = background_rows(&engine)
                .await
                .into_iter()
                .find(|row| row["kind"] == "workflow")
            else {
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            };
            if row["agents"].as_u64().unwrap_or(0) >= 1 {
                return row;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the run never appeared with progress");
    assert_eq!(row["chatId"], "chat-1");
    assert_eq!(row["processId"], "wf-1");
    assert_eq!(row["command"], "slow");
    assert_eq!(row["running"], true);

    // Stopping through the popover's handle settles the run and the row
    // leaves the list — the transcript chip carries the outcome.
    engine
        .handle(
            methods::STOP_WORKFLOW,
            json!({"chatId": "chat-1", "callId": "wf-1"}),
        )
        .await
        .unwrap();
    wait_for(&engine, |s| {
        part(s, "wf-1").is_some_and(|p| p["subagentStatus"] == "cancelled")
    })
    .await;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if background_rows(&engine).await.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the settled run never left the list");
}

#[tokio::test]
async fn deleting_the_chat_leaves_no_run_directory_behind() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![
        launch(
            "wf-1",
            "slow",
            single(),
            "log('started'); return await agent('Take forever', { step: 's' });",
            Value::Null,
        ),
        ScriptedReply::text("Waiting."),
    ])
    .with_chat_script("Take forever", vec![ScriptedReply::Silent]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    let (_, mut sessions) = common::subscribe(&engine, "chat-1").await;
    common::run_workflow_prompt(&engine, "chat-1", &fixture.cwd(), "Go slow").await;
    common::wait_for_requests(&provider, 3).await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
    assert_eq!(workflow_dirs(&fixture).len(), 1);

    engine
        .handle(
            methods::MUTATE,
            json!({ "op": "deleteChat", "chatId": "chat-1" }),
        )
        .await
        .unwrap();
    // The cancelled run settles after the delete; once it unregisters it
    // must not have written its log or result back into the removed directory.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let RpcReply::Value(reply) = engine
                .handle(
                    methods::STOP_WORKFLOW,
                    json!({"chatId": "chat-1", "callId": "wf-1"}),
                )
                .await
                .unwrap()
            else {
                panic!("value reply")
            };
            if reply["stopped"] == false {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the run unregistered");
    assert!(!fixture.data_dir.path().join("subagents/chat-1").exists());
    wait_for_requests_exact(&provider, 3).await;
}

#[tokio::test]
async fn a_restart_settles_a_live_run_as_failed() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![
        launch(
            "wf-1",
            "slow",
            single(),
            "return await agent('Take forever', { step: 's' });",
            Value::Null,
        ),
        ScriptedReply::text("Waiting."),
    ])
    .with_chat_script("Take forever", vec![ScriptedReply::Silent]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    common::run_workflow_prompt(&engine, "chat-1", &fixture.cwd(), "Go slow").await;
    common::wait_for_requests(&provider, 3).await;
    wait_for(&engine, |s| {
        part(s, "wf-1#item-0").is_some_and(|p| p["subagentStatus"] == "running")
    })
    .await;
    drop(engine);

    let fresh = ScriptedProvider::new(vec![]);
    let engine = fixture.engine(&fresh);
    let snapshot = common::transcript_snapshot(&engine, "chat-1").await;
    assert_eq!(part(&snapshot, "wf-1").unwrap()["subagentStatus"], "failed");
    assert!(
        fresh.requests().is_empty(),
        "a run is never resumed on its own"
    );
}

#[tokio::test]
async fn a_script_that_does_not_parse_fails_the_call() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![
        launch("wf-1", "broken", single(), "const = ;", Value::Null),
        ScriptedReply::text("Fixing it."),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    let (_, mut sessions) = common::subscribe(&engine, "chat-1").await;
    common::run_workflow_prompt(&engine, "chat-1", &fixture.cwd(), "Run it").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
    let requests = provider.requests();
    let result = requests[1]
        .messages
        .iter()
        .find_map(|m| match m {
            Message::ToolResult(r) if r.tool_call_id == "wf-1" => Some(r),
            _ => None,
        })
        .unwrap();
    assert!(result.is_error);
    assert!(format!("{:?}", result.content).contains("does not parse"));
    assert!(workflow_dirs(&fixture).is_empty());
}

/// The launch's own error result, for a call refused before any run starts.
async fn refused_launch(arguments: Value) -> String {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::tool_call("wf-1", "Workflow", arguments),
        ScriptedReply::text("Fixing it."),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    let (_, mut sessions) = common::subscribe(&engine, "chat-1").await;
    common::run_workflow_prompt(&engine, "chat-1", &fixture.cwd(), "Run it").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
    let requests = provider.requests();
    let result = requests[1]
        .messages
        .iter()
        .find_map(|m| match m {
            Message::ToolResult(r) if r.tool_call_id == "wf-1" => Some(r),
            _ => None,
        })
        .unwrap();
    assert!(result.is_error);
    assert!(workflow_dirs(&fixture).is_empty());
    format!("{:?}", result.content)
}

#[tokio::test]
async fn a_missing_or_malformed_plan_fails_the_call() {
    let script = "return await agent('x', { step: 's' });";
    let missing = refused_launch(json!({"name": "n", "script": script})).await;
    assert!(missing.contains("plan is required"), "{missing}");
    let cyclic = refused_launch(json!({"name": "n", "script": script, "plan": {"steps": [
        {"id": "a", "title": "A", "after": ["b"]},
        {"id": "b", "title": "B", "after": ["a"]},
    ]}}))
    .await;
    assert!(cyclic.contains("cycle"), "{cyclic}");
}

#[tokio::test]
async fn a_script_that_leaves_its_plan_fails_the_run() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![
        launch(
            "wf-1",
            "drift",
            single(),
            "await agent('Audit a', { step: 's' }); return await agent('Extra', { step: 'extra' });",
            Value::Null,
        ),
        ScriptedReply::text("Waiting."),
        ScriptedReply::text("It drifted."),
    ])
    .with_chat_script("Audit a", vec![ScriptedReply::text("A ok")]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    common::run_workflow_prompt(&engine, "chat-1", &fixture.cwd(), "Run it").await;
    common::wait_for_requests(&provider, 4).await;
    let snapshot = wait_for(&engine, |s| {
        parts(s)
            .iter()
            .any(|p| p["kind"] == "workflowResult" && p["failed"] == true)
    })
    .await;
    let report = last_user_text(provider.requests().last().unwrap());
    assert!(report.contains("\"extra\" is not in the plan"), "{report}");
    assert!(
        part(&snapshot, "wf-1#item-1").is_none(),
        "the refused agent never got a chip"
    );
}

/// A key the call did not pass refuses the run before any child sees the
/// word `undefined` (a v0.11.0 run wrote its file to `undefined/undefined`
/// and finished), and the report names the key and the keys it does have.
#[tokio::test]
async fn a_script_reading_a_missing_args_key_fails_the_run() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![
        launch(
            "wf-1",
            "scratch",
            single(),
            "return await agent('Write to ' + args.projectRoot + '/' + args.fileName, { step: 's' });",
            json!({"projectRoot": "/repo"}),
        ),
        ScriptedReply::text("Waiting."),
        ScriptedReply::text("It failed."),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    common::run_workflow_prompt(&engine, "chat-1", &fixture.cwd(), "Run it").await;
    common::wait_for_requests(&provider, 3).await;
    let snapshot = wait_for(&engine, |s| {
        parts(s)
            .iter()
            .any(|p| p["kind"] == "workflowResult" && p["failed"] == true)
    })
    .await;
    let report = last_user_text(provider.requests().last().unwrap());
    assert!(
        report.contains("args.fileName is not set (this run's args has projectRoot)"),
        "{report}"
    );
    assert!(
        report.contains("an edited script or args"),
        "the resume note offers new args: {report}"
    );
    assert!(
        part(&snapshot, "wf-1#item-0").is_none(),
        "no child saw the word"
    );
    assert_eq!(part(&snapshot, "wf-1").unwrap()["subagentStatus"], "failed");
}

/// A `Workflow` call with `args` as a JSON string (models double-encode
/// object parameters) runs on the object it encodes; a scalar is refused
/// at the call, since every key read off it would be `undefined`.
#[tokio::test]
async fn a_json_string_args_is_parsed_and_a_scalar_is_refused() {
    let fixture = Fixture::new();
    let script =
        "return await agent('Write to ' + args.projectRoot + '/' + args.fileName, { step: 's' });";
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::tool_call(
            "wf-1",
            "Workflow",
            json!({"name": "scratch", "plan": single(), "script": script,
                   "args": "{\"projectRoot\": \"/repo\", \"fileName\": \"notes.txt\"}"}),
        ),
        ScriptedReply::text("Waiting."),
        ScriptedReply::text("Written."),
    ])
    .with_chat_script("Write to /repo/notes.txt", vec![ScriptedReply::text("ok")]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    common::run_workflow_prompt(&engine, "chat-1", &fixture.cwd(), "Run it").await;
    // Launch, the parent's reply, the child, then the report Turn.
    common::wait_for_requests(&provider, 4).await;
    wait_for(&engine, |s| {
        parts(s)
            .iter()
            .any(|p| p["kind"] == "workflowResult" && p["failed"] == false)
    })
    .await;
    let report = last_user_text(provider.requests().last().unwrap());
    assert!(report.contains("\"ok\""), "{report}");
    let dirs = workflow_dirs(&fixture);
    assert_eq!(dirs.len(), 1);
    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(dirs[0].join("args.json")).unwrap()).unwrap();
    assert_eq!(
        saved,
        json!({"projectRoot": "/repo", "fileName": "notes.txt"})
    );

    let plan = json!({"name": "n", "plan": single(), "script": script});
    let mut scalar = plan.clone();
    scalar["args"] = json!("/repo");
    let text = refused_launch(scalar).await;
    assert!(
        text.contains("args must be a JSON object, not the string \\\"/repo\\\""),
        "{text}"
    );
    let mut scalar = plan.clone();
    scalar["args"] = json!(3);
    let number = refused_launch(scalar).await;
    assert!(
        number.contains("args must be a JSON object, not the number 3"),
        "{number}"
    );
    let mut scalar = plan;
    scalar["args"] = json!("not json");
    let prose = refused_launch(scalar).await;
    assert!(
        prose.contains("args must be a JSON object, not the string \\\"not json\\\""),
        "{prose}"
    );
}

/// A rewind that cuts the Turn which launched a run stops the run
/// (ADR-rewind-to-a-message-is-all-or-nothing): its continuation would
/// report into a conversation that no longer contains its Turn, so the
/// cut's stops land exactly where `StopWorkflow`'s do — cancelled, no
/// report, the row off the background list.
#[tokio::test]
async fn a_rewind_stops_the_runs_its_cut_turns_launched() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![
        launch(
            "wf-1",
            "slow",
            single(),
            "return await agent('Take forever', { step: 's' });",
            Value::Null,
        ),
        ScriptedReply::text("Waiting."),
    ])
    .with_chat_script("Take forever", vec![ScriptedReply::Silent]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    let (_, mut sessions) = common::subscribe(&engine, "chat-1").await;
    common::run_workflow_prompt(&engine, "chat-1", &fixture.cwd(), "Go slow").await;
    common::wait_for_requests(&provider, 3).await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;

    let RpcReply::Value(plan) = engine
        .handle(
            methods::REWIND_TO_MESSAGE,
            json!({
                "chatId": "chat-1",
                "messageId": common::message_id("Go slow"),
            }),
        )
        .await
        .unwrap()
    else {
        panic!("value reply")
    };
    assert_eq!(plan["conflicts"], json!([]), "{plan}");
    let RpcReply::Value(done) = engine
        .handle(
            methods::CONFIRM_REWIND,
            json!({"chatId": "chat-1", "planId": plan["planId"]}),
        )
        .await
        .unwrap()
    else {
        panic!("value reply")
    };
    assert_eq!(done["applied"], true, "{done}");

    // The run settles cancelled and leaves the background list.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if background_rows(&engine).await.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the cut run never left the background list");
    // No report Turn ever reaches the model.
    wait_for_requests_exact(&provider, 3).await;
    let snapshot = common::transcript_snapshot(&engine, "chat-1").await;
    assert!(
        snapshot["reset"].as_array().unwrap().is_empty(),
        "the launching Turn is cut: {snapshot}"
    );
}

#[tokio::test]
async fn a_rewind_after_compaction_keeps_a_retained_turns_workflow() {
    let fixture = Fixture::new();
    let overflowing = Usage {
        input: 260_000,
        output: 500,
        total_tokens: 260_500,
        ..common::fixed_usage()
    };
    let provider = ScriptedProvider::new(vec![
        launch(
            "wf-1",
            "keep me",
            single(),
            "return await agent('Take forever', { step: 's' });",
            Value::Null,
        ),
        ScriptedReply::text_with_usage("Waiting.", overflowing),
        ScriptedReply::text("summary of the launcher"),
        ScriptedReply::text("later work done"),
    ])
    .with_chat_script("Take forever", vec![ScriptedReply::Silent]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    let (_, mut sessions) = common::subscribe(&engine, "chat-1").await;
    common::run_workflow_prompt(&engine, "chat-1", &fixture.cwd(), "Launch and wait").await;
    common::wait_for_requests(&provider, 3).await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;

    // The next Turn first compacts the launcher out of replayed History.
    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "Later work").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
    let snapshot = common::transcript_snapshot(&engine, "chat-1").await;
    assert!(
        snapshot.to_string().contains("compactionDivider"),
        "{snapshot}"
    );
    assert!(
        part(&snapshot, "wf-1").is_some(),
        "the transcript retains the launcher"
    );

    let RpcReply::Value(plan) = engine
        .handle(
            methods::REWIND_TO_MESSAGE,
            json!({"chatId": "chat-1", "messageId": common::message_id("Later work")}),
        )
        .await
        .unwrap()
    else {
        panic!("value reply")
    };
    assert_eq!(plan["workflowsToStop"], json!([]), "{plan}");
    let RpcReply::Value(done) = engine
        .handle(
            methods::CONFIRM_REWIND,
            json!({"chatId": "chat-1", "planId": plan["planId"]}),
        )
        .await
        .unwrap()
    else {
        panic!("value reply")
    };
    assert_eq!(done["applied"], true, "{done}");

    assert_eq!(background_rows(&engine).await.len(), 1);
    let snapshot = common::transcript_snapshot(&engine, "chat-1").await;
    assert!(
        part(&snapshot, "wf-1").is_some(),
        "the kept Turn keeps its run"
    );
    assert!(!snapshot.to_string().contains("Later work"));
}

fn has_workflow_tool(request: &common::RecordedRequest) -> bool {
    request.tool_names.iter().any(|name| name == "Workflow")
}

fn has_agent_tool(request: &common::RecordedRequest) -> bool {
    request.tool_names.iter().any(|name| name == "Agent")
}

fn asserts_no_workflow(request: &common::RecordedRequest) {
    assert!(
        !has_workflow_tool(request),
        "Workflow tool must not mount: {:?}",
        request.tool_names
    );
    assert!(
        !request
            .tool_descriptions
            .iter()
            .any(|desc| desc.contains("QuickJS") || desc.contains("agent()")),
        "Workflow schema/description must not be sent: {:?}",
        request.tool_descriptions
    );
    let system = request
        .system_prompt
        .as_deref()
        .expect("system prompt present");
    assert!(
        !system.contains("`Workflow`"),
        "available_tools must not list Workflow: {system}"
    );
}

#[tokio::test]
async fn ordinary_turns_omit_workflow_while_explicit_slash_mounts_it_for_that_turn_only() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::text("plain 1"),
        ScriptedReply::text("plain 2"),
        ScriptedReply::text("explicit 1"),
        ScriptedReply::text("plain 3"),
        ScriptedReply::text("explicit 2"),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    let (_, mut sessions) = common::subscribe(&engine, "chat-1").await;

    // 1. Ordinary prompt asking in prose for Workflow -> no Workflow, Agent remains.
    common::run_prompt(
        &engine,
        "chat-1",
        &fixture.cwd(),
        "请使用 Workflow 工具完成",
    )
    .await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;

    // 2. Ordinary prompt quoting the exact header line without workflowRequested: true -> still no Workflow.
    common::run_prompt(
        &engine,
        "chat-1",
        &fixture.cwd(),
        &format!(
            "explain this line:\n\n{}",
            holt_proto::WORKFLOW_BLOCK_HEADER
        ),
    )
    .await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;

    // 3. Explicit `/workflow` -> Workflow mounts with full schema and prompt entry.
    common::run_workflow_prompt(&engine, "chat-1", &fixture.cwd(), "audit one").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;

    // 4. Following ordinary message -> does not inherit from history.
    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "follow up normally").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;

    // 5. Explicit `/workflow` again -> Workflow mounts again.
    common::run_workflow_prompt(&engine, "chat-1", &fixture.cwd(), "audit two").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;

    let requests = provider.requests();
    assert_eq!(requests.len(), 5);

    for idx in [0, 1, 3] {
        asserts_no_workflow(&requests[idx]);
        assert!(
            has_agent_tool(&requests[idx]),
            "request {idx} must retain Agent"
        );
        assert!(
            requests[idx]
                .system_prompt
                .as_deref()
                .is_some_and(|s| s.contains("`Agent`"))
        );
    }

    for idx in [2, 4] {
        assert!(
            has_workflow_tool(&requests[idx]),
            "request {idx} missing Workflow"
        );
        assert!(
            has_agent_tool(&requests[idx]),
            "request {idx} missing Agent"
        );
        let wf_index = requests[idx]
            .tool_names
            .iter()
            .position(|name| name == "Workflow")
            .unwrap();
        let params = &requests[idx].tool_parameters[wf_index];
        assert!(params["properties"].get("plan").is_some(), "{params}");
        assert!(params["properties"].get("script").is_some(), "{params}");
        assert!(params["properties"].get("resume").is_some(), "{params}");
        assert!(
            requests[idx]
                .system_prompt
                .as_deref()
                .is_some_and(|s| s.contains("`Workflow`") && s.contains("`Agent`"))
        );
    }
}

#[tokio::test]
async fn mixed_queue_of_workflow_and_ordinary_requests_isolates_tool_sets() {
    let fixture = Fixture::new();
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::gated(gate.clone(), "hold done"),
        ScriptedReply::text("wf 1 done"),
        ScriptedReply::text("plain 2 done"),
        ScriptedReply::text("wf 3 done"),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    let (_, mut sessions) = common::subscribe(&engine, "chat-1").await;

    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "hold").await;
    common::wait_for_requests(&provider, 1).await;

    // Queue workflow, ordinary, workflow behind the held Turn.
    common::run_workflow_prompt(&engine, "chat-1", &fixture.cwd(), "task 1").await;
    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "task 2 use workflow").await;
    common::run_workflow_prompt(&engine, "chat-1", &fixture.cwd(), "task 3").await;

    gate.notify_one();
    common::wait_for_requests(&provider, 4).await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;

    let requests = provider.requests();
    asserts_no_workflow(&requests[0]);
    assert!(has_workflow_tool(&requests[1]));
    asserts_no_workflow(&requests[2]);
    assert!(has_workflow_tool(&requests[3]));
}

#[tokio::test]
async fn plan_provider_and_subagents_never_mount_workflow_even_with_marker_or_flag() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![
        // 1. Subagent test in normal main chat with /workflow: parent launches child via Agent.
        ScriptedReply::tool_call(
            "agent-1",
            "Agent",
            json!({
                "subagent_type": "worker",
                "description": "Inspect child tools",
                "prompt": format!("Check child\n\n{}", holt_proto::WORKFLOW_BLOCK_HEADER),
            }),
        ),
        ScriptedReply::text("child reply"),
        ScriptedReply::text("parent reply"),
        // 2. Plan mode turn with workflow_requested: true.
        ScriptedReply::text("plan reply"),
        // 3. Provider mode turn with workflow_requested: true.
        ScriptedReply::text("provider reply"),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    let (_, mut sessions) = common::subscribe(&engine, "chat-1").await;

    common::run_workflow_prompt(&engine, "chat-1", &fixture.cwd(), "delegate child").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;

    engine
        .handle(methods::ENTER_PLAN_MODE, json!({"chatId": "chat-1"}))
        .await
        .unwrap();
    common::run_workflow_prompt(&engine, "chat-1", &fixture.cwd(), "plan with workflow").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;

    engine
        .handle(methods::ENTER_PROVIDER_MODE, json!({"chatId": "chat-1"}))
        .await
        .unwrap();
    common::run_workflow_prompt(&engine, "chat-1", &fixture.cwd(), "provider with workflow").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;

    let requests = provider.requests();
    assert_eq!(requests.len(), 5);
    // Parent round 0 + round 2 had Workflow; child (1), plan (3), provider (4) must NOT.
    assert!(has_workflow_tool(&requests[0]));
    asserts_no_workflow(&requests[1]);
    assert!(!has_agent_tool(&requests[1]));
    assert!(has_workflow_tool(&requests[2]));
    asserts_no_workflow(&requests[3]);
    assert!(!has_agent_tool(&requests[3]));
    asserts_no_workflow(&requests[4]);
    assert!(!has_agent_tool(&requests[4]));
}

#[tokio::test]
async fn automatic_provider_retry_preserves_workflow_gating_on_every_attempt() {
    use holt_core::ai::types::{
        AssistantMessage, AssistantMessageEvent, DoneReason, ErrorReason, Model, StopReason,
        TextContent,
    };
    use std::sync::{Arc, Mutex};

    let fixture = Fixture::new();
    let seen_tools: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_prompts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let attempt_in_turn = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    let tools_log = Arc::clone(&seen_tools);
    let prompts_log = Arc::clone(&seen_prompts);
    let attempts = Arc::clone(&attempt_in_turn);
    let stream_fn: holt_core::agent::types::StreamFn =
        Arc::new(move |model: &Model, context, _options| {
            tools_log.lock().unwrap().push(
                context
                    .tools
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .map(|t| t.name.clone())
                    .collect(),
            );
            prompts_log
                .lock()
                .unwrap()
                .push(context.system_prompt.clone().unwrap_or_default());

            let stream =
                holt_core::ai::utils::event_stream::create_assistant_message_event_stream();
            let mut message = AssistantMessage {
                api: model.api.clone(),
                provider: model.provider.clone(),
                model: model.id.clone(),
                usage: common::fixed_usage(),
                timestamp: 1,
                ..Default::default()
            };
            // Attempts 0 and 2 (first attempt of Turn 1 and Turn 2) emit Start + retryable Error.
            let n = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n.is_multiple_of(2) {
                stream.push(AssistantMessageEvent::Start {
                    partial: message.clone(),
                });
                message.stop_reason = StopReason::Error;
                message.error_message = Some("overloaded_error".into());
                stream.push(AssistantMessageEvent::Error {
                    reason: ErrorReason::Error,
                    error: message,
                });
            } else {
                message.content = vec![holt_core::ai::types::AssistantContent::Text(TextContent {
                    text: format!("ok attempt {n}"),
                    ..Default::default()
                })];
                message.stop_reason = StopReason::Stop;
                stream.push(AssistantMessageEvent::Done {
                    reason: DoneReason::Stop,
                    message,
                });
            }
            Ok(stream)
        });

    let engine = holt_engine::LocalEngine::assemble(&holt_engine::EngineConfig {
        data_dir: fixture.data_dir.path().to_path_buf(),
        personal_skills_dir: Some(fixture.personal_dir.path().to_path_buf()),
        stream_fn: Some(stream_fn),
        search_backend_resolver: None,
        clock: None,
        exec_shell: None,
    })
    .unwrap();
    common::setup_chat(&engine, "chat-1").await;
    let (_, mut sessions) = common::subscribe(&engine, "chat-1").await;
    let RpcReply::Stream(mut notices) = engine
        .handle(methods::WATCH_TURN_RETRY, json!({}))
        .await
        .unwrap()
    else {
        panic!("WatchTurnRetry stream");
    };

    // 1. Authorized `/workflow` Turn retries once: both attempts keep Workflow.
    common::run_workflow_prompt(&engine, "chat-1", &fixture.cwd(), "retry workflow").await;
    let notice = common::next_frame(&mut notices).await;
    engine
        .handle(
            methods::RETRY_TURN_NOW,
            json!({ "chatId": "chat-1", "retryId": notice["retryId"] }),
        )
        .await
        .unwrap();
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;

    // 2. Ordinary Turn retries once: neither attempt mounts Workflow.
    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "retry ordinary").await;
    let notice = common::next_frame(&mut notices).await;
    engine
        .handle(
            methods::RETRY_TURN_NOW,
            json!({ "chatId": "chat-1", "retryId": notice["retryId"] }),
        )
        .await
        .unwrap();
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;

    let _ = &mut notices;
    let tools = seen_tools.lock().unwrap();
    let prompts = seen_prompts.lock().unwrap();
    assert_eq!(tools.len(), 4);
    assert!(tools[0].iter().any(|t| t == "Workflow"));
    assert!(tools[1].iter().any(|t| t == "Workflow"));
    assert!(prompts[0].contains("`Workflow`"));
    assert!(prompts[1].contains("`Workflow`"));

    assert!(!tools[2].iter().any(|t| t == "Workflow"));
    assert!(!tools[3].iter().any(|t| t == "Workflow"));
    assert!(tools[2].iter().any(|t| t == "Agent"));
    assert!(tools[3].iter().any(|t| t == "Agent"));
    assert!(!prompts[2].contains("`Workflow`"));
    assert!(!prompts[3].contains("`Workflow`"));
}

#[tokio::test]
async fn ordinary_turns_and_empty_preview_do_not_disturb_a_live_workflow() {
    let fixture = Fixture::new();
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let provider = ScriptedProvider::new(vec![
        launch(
            "wf-1",
            "slow",
            single(),
            "return await agent('Hold child', { step: 's' });",
            Value::Null,
        ),
        ScriptedReply::text("Launched."),
        ScriptedReply::text("Ordinary reply."),
        ScriptedReply::text("Report handled."),
    ])
    .with_chat_script(
        "Hold child",
        vec![ScriptedReply::gated(gate.clone(), "child finished")],
    );
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    let (_, mut sessions) = common::subscribe(&engine, "chat-1").await;

    common::run_workflow_prompt(&engine, "chat-1", &fixture.cwd(), "start slow").await;
    common::wait_for_requests(&provider, 3).await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
    assert_eq!(background_rows(&engine).await.len(), 1);

    // An ordinary Turn and an empty-queue preview run while the background workflow stays alive.
    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "check status").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
    let RpcReply::Value(preview) = engine
        .handle(methods::PREVIEW_CHAT_CONTEXT, json!({"chatId": "chat-1"}))
        .await
        .unwrap()
    else {
        panic!("PreviewChatContext value");
    };
    let preview_tools: Vec<&str> = preview["entries"][1]["children"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(!preview_tools.contains(&"Workflow"), "{preview_tools:?}");
    assert_eq!(background_rows(&engine).await.len(), 1);

    // Release the child; the workflow delivers its report cleanly (without Workflow tool).
    gate.notify_one();
    common::wait_for_requests(&provider, 5).await;
    wait_for(&engine, |s| {
        parts(s).iter().any(|p| p["kind"] == "workflowResult")
            && s["reset"].as_array().unwrap().last().unwrap()["status"] == "complete"
    })
    .await;
    let requests = provider.requests();
    asserts_no_workflow(&requests[3]);
    asserts_no_workflow(&requests[4]);
    assert!(background_rows(&engine).await.is_empty());
}
