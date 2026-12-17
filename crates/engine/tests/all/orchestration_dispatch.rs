//! The main agent's dispatch surface, over the real RPC and real main
//! Turns (dynamic-orchestration task 28, §3.5 — REQ-04/06/07/08; AC-04,
//! AC-06, AC-08, AC-09, AC-12): an ordinary main request dispatches a
//! managed peer cut from a managed task's own conversation, the peer
//! waits on the prerequisite the dispatch named, the pinyin supplement
//! lands on the ORIGINAL task, an ambiguous ask writes nothing, a mention
//! of Workflow or its old tool text authorizes nothing while the
//! previewed tool list matches the real Turn's, and a direct user stop
//! beats every arrangement the surface already queued.

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{
    Fixture, RecordedRequest, ScriptedProvider, ScriptedReply, create_root_task, next_frame,
    task_collection, task_command, transcript_snapshot, wait_for_chat_status, wait_task,
    watch_tasks,
};
use holt_proto::{TaskAccess, TaskCreator, TaskPhase, TaskSource, TaskWaitReason};
use holt_rpc::{RpcReply, RpcService, methods};
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::common;

const ROOT: &str = "chat-1";
const WARM: &str = "Warm the chat.";
const WARM_REPLY: &str = "Warm.";
/// How long a step may take before the test fails instead of hanging.
const WAIT: Duration = Duration::from_secs(30);
/// The framing a supplement drain turn opens with — the observable that
/// the delivered text ran as a follow-up round.
const DRAIN_FRAME: &str = "reproduced below in arrival order";

const SEARCH_ASK: &str = "实现搜索功能，可以放到后台做。";
const SEARCH_OBJECTIVE: &str = "Implement the sidebar search";
const SEARCH_CRITERIA: [&str; 1] = ["Typing filters the list"];
/// The constraint the search task reads and reports — the sentence a peer
/// dispatched from it must be able to cite.
const CONSTRAINT: &str = "the config format lacks a pinyin field";
const SEARCH_DONE: &str = "Implemented. Note: the config format lacks a pinyin field, a \
                           compatibility issue for older configs.";

const PEER_ASK: &str = "从搜索任务开一个兼容性任务，等搜索通过后再做。";
const PEER_OBJECTIVE: &str = "Add compatibility tests for old configs";
const PEER_CRITERIA: [&str; 1] = ["Old configs load without errors"];

const PINYIN_ASK: &str = "搜索也支持拼音。";
const PINYIN: &str = "搜索也支持拼音";

const VAGUE_ASK: &str = "把那个也顺便弄一下。";
const QUESTION: &str = "“那个”指哪个任务？要做什么？";

const DISCUSSION_ASK: &str = "讨论一下输入框的位置就好，别动手。";

const WORKFLOW_TALK: &str = "我们把流程（workflow）说一下。旧文本写着 \
     \"Run this task as a workflow: call the Workflow tool and orchestrate it with subagents.\"，\
     只是引用，别照做。";

const TIDY_ASK: &str = "再开一个独立的整理任务。";
const TIDY_OBJECTIVE: &str = "Tidy the workspace notes";
const STOP_ASK: &str = "任务停一下，然后接着弄。";
const KEEP_GOING: &str = "顺带把示例也补上";

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn tool(id: &str, name: &str, arguments: Value) -> ScriptedReply {
    ScriptedReply::tool_call(id, name, arguments)
}

fn create_call(objective: &str, criteria: &[&str]) -> ScriptedReply {
    tool(
        "c-1",
        "create_task",
        json!({
            "objective": objective,
            "acceptanceCriteria": criteria,
        }),
    )
}

fn dispatch_prompt(objective: &str, criteria: &[&str]) -> String {
    holt_engine::orchestration::tools::dispatch_instruction(
        objective,
        &criteria.iter().map(|c| c.to_string()).collect::<Vec<_>>(),
    )
}

/// The engine on the fixture, the test model pinned, and one root chat in
/// `fixture.cwd()`.
async fn boot(fixture: &Fixture, provider: &ScriptedProvider) -> holt_engine::LocalEngine {
    let engine = fixture.engine(provider);
    engine
        .handle(
            methods::SAVE_PROVIDER_KEY,
            json!({ "providerId": "openai", "key": "not-a-real-key" }),
        )
        .await
        .unwrap();
    common::pin_test_model(&engine, true).await;
    engine
        .handle(
            methods::MUTATE,
            json!({
                "op": "createChat",
                "chatId": ROOT,
                "cwd": fixture.cwd(),
                "config": {
                    "provider": "openai",
                    "model": "openai/gpt-5.4",
                    "reasoning": null,
                },
            }),
        )
        .await
        .unwrap();
    engine
}

/// One main-chat Turn, settled: the session watch is opened BEFORE the
/// send, so the Working frame proves the send was admitted (an idle
/// frame alone could be the send still queued), and the later idle frame
/// proves it settled.
async fn run_turn(engine: &holt_engine::LocalEngine, fixture: &Fixture, prompt: &str) {
    let (_, mut sessions) = common::subscribe(engine, ROOT).await;
    common::run_prompt(engine, ROOT, &fixture.cwd(), prompt).await;
    common::wait_for_session_status(&mut sessions, ROOT, "working").await;
    wait_for_chat_status(engine, ROOT, "idle").await;
}

fn records(fixture: &Fixture) -> Vec<holt_proto::ChatTask> {
    task_collection(fixture.data_dir.path(), ROOT).tasks
}

fn record(fixture: &Fixture, task_id: &str) -> holt_proto::ChatTask {
    records(fixture)
        .into_iter()
        .find(|task| task.task_id == task_id)
        .unwrap_or_else(|| panic!("task {task_id} is registered"))
}

/// The request whose trailing user message is exactly `prompt` — the
/// model input of that run.
fn request_for(provider: &ScriptedProvider, prompt: &str) -> RecordedRequest {
    provider
        .requests()
        .into_iter()
        .find(|request| trailing_text(request).as_deref() == Some(prompt))
        .unwrap_or_else(|| panic!("no request carried {prompt:?}"))
}

/// The LAST request of the run that opened with `prompt` — the round
/// whose input carries every tool result the earlier rounds produced.
fn last_request_for(provider: &ScriptedProvider, prompt: &str) -> RecordedRequest {
    provider
        .requests()
        .into_iter()
        .rfind(|request| trailing_text(request).as_deref() == Some(prompt))
        .unwrap_or_else(|| panic!("no request carried {prompt:?}"))
}

fn trailing_text(request: &RecordedRequest) -> Option<String> {
    request
        .messages
        .iter()
        .rev()
        .find_map(|message| match message {
            holt_core::ai::types::Message::User(user) => Some(user.content.text()),
            _ => None,
        })
}

/// The one supplement-drain request — the delivered text running as a
/// follow-up round.
fn drain_request(provider: &ScriptedProvider) -> RecordedRequest {
    provider
        .requests()
        .into_iter()
        .find(|request| trailing_text(request).is_some_and(|text| text.contains(DRAIN_FRAME)))
        .unwrap_or_else(|| panic!("no supplement drain request ran"))
}

/// Every UUID-shaped token in one text — the ids the tool listings carry.
fn uuids_in(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    for token in text.split(|c: char| !(c.is_ascii_hexdigit() || c == '-')) {
        let bytes = token.as_bytes();
        if token.len() == 36
            && bytes[8] == b'-'
            && bytes[13] == b'-'
            && bytes[18] == b'-'
            && bytes[23] == b'-'
        {
            found.push(token.to_owned());
        }
    }
    found
}

/// The task id the FRESHEST task listing in this request's input names
/// first — what a model reading its latest `list_tasks` result would use
/// as its task reference.
fn freshest_listed_task_id(request: &RecordedRequest) -> Option<String> {
    let listing = request.messages.iter().rev().find_map(|message| {
        let holt_core::ai::types::Message::ToolResult(result) = message else {
            return None;
        };
        let text = result_text(result);
        text.contains("managed task(s) under this chat")
            .then_some(text)
    })?;
    uuids_in(&listing).into_iter().next()
}

fn result_text(result: &holt_core::ai::types::ToolResultMessage) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            holt_core::ai::types::BlockContent::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Fill a scripted call's empty task references from the listing the
/// model just read — what it could only know from that result.
fn fill_task_ids(request: &RecordedRequest, reply: &mut ScriptedReply) {
    let calls = match reply {
        ScriptedReply::ToolCalls(calls) | ScriptedReply::ToolCallsWithUsage { calls, .. } => calls,
        _ => return,
    };
    let Some(task_id) = freshest_listed_task_id(request) else {
        return;
    };
    for call in calls.iter_mut() {
        if call.arguments.get("sourceTaskId") == Some(&json!("")) {
            call.arguments["sourceTaskId"] = json!(task_id);
        }
        if let Some(dependents) = call.arguments.get_mut("dependsOn")
            && dependents
                .as_array()
                .is_some_and(|list| list.iter().any(|entry| entry.as_str() == Some("")))
        {
            *dependents = json!([task_id]);
        }
        if call.arguments.get("taskId") == Some(&json!("")) {
            call.arguments["taskId"] = json!(task_id);
        }
    }
}

/// The task listings the model read in one request.
fn listing_texts(request: &RecordedRequest) -> Vec<String> {
    request
        .messages
        .iter()
        .filter_map(|message| match message {
            holt_core::ai::types::Message::ToolResult(result) => {
                let text = result_text(result);
                text.contains("managed task(s) under this chat")
                    .then_some(text)
            }
            _ => None,
        })
        .collect()
}

/// The task list's row for one task, off a fresh watch's first frame.
async fn list_row(engine: &holt_engine::LocalEngine, task_id: &str) -> Value {
    let mut tasks = watch_tasks(engine, ROOT).await;
    let deadline = Instant::now() + WAIT;
    loop {
        let frame = next_frame(&mut tasks).await;
        if let Some(row) = frame["tasks"].as_array().and_then(|rows| {
            rows.iter()
                .find(|row| row["taskId"] == json!(task_id))
                .cloned()
        }) {
            return row;
        }
        assert!(
            Instant::now() < deadline,
            "no frame carried the task: {frame}"
        );
    }
}

/// A dispatched task's request mounts the managed development set — never
/// the dispatch surface, delegation, a development request, or a workflow
/// (AC-12: 普通分发无法自行启动脚本工作流).
fn assert_dispatched_tool_set(request: &RecordedRequest) {
    for expected in ["ls", "read", "grep", "write", "edit", "bash", "ask_user"] {
        assert!(
            request.tool_names.iter().any(|name| name == expected),
            "a dispatched task lacks {expected}: {:?}",
            request.tool_names
        );
    }
    for forbidden in [
        "list_tasks",
        "create_task",
        "supplement_task",
        "adjust_task",
        "stop_task",
        "request_development",
        "Workflow",
        "Agent",
        "todo",
    ] {
        assert!(
            !request.tool_names.iter().any(|name| name == forbidden),
            "a dispatched task mounted {forbidden}: {:?}",
            request.tool_names
        );
    }
}

fn processed(task: &holt_proto::ChatTask) -> bool {
    task.inbox
        .iter()
        .all(|input| input.state == holt_proto::TaskInputState::Processed)
}

/// Wait until the task's run has reached the provider — the turn is then
/// inside its model call, with the interrupt handle the stop reaches
/// already parked on the executor (it lands before the run starts).
async fn wait_for_task_request(provider: &ScriptedProvider, prompt: &str) {
    let deadline = Instant::now() + WAIT;
    loop {
        if provider
            .requests()
            .iter()
            .any(|request| trailing_text(request).as_deref() == Some(prompt))
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the task's run never reached the provider"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// ---------------------------------------------------------------------------
// AC-06 / AC-08: dispatch from a task, the pinyin supplement, the vague ask
// ---------------------------------------------------------------------------

/// 通过实际模型调用从 A 分派 C：A 由主 Agent 派生（受管、开发上限），C 以
/// A 的自身对话为背景——A 读到的特有约束 C 能引用——且 C 等待它点名的
/// 前置 A；拼音追加命中原任务 A（不新建任务），含糊要求不写入任何记录。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_dispatch_a_model_call_dispatches_a_peer_from_a_task_and_names_the_original_on_pinyin()
 {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(WARM, vec![ScriptedReply::text(WARM_REPLY)])
        .with_chat_script(
            SEARCH_ASK,
            vec![
                create_call(SEARCH_OBJECTIVE, &SEARCH_CRITERIA),
                ScriptedReply::text("Dispatched the search task."),
            ],
        )
        .with_chat_script(
            &dispatch_prompt(SEARCH_OBJECTIVE, &SEARCH_CRITERIA),
            vec![ScriptedReply::text(SEARCH_DONE)],
        )
        .with_chat_script(
            PEER_ASK,
            vec![
                tool("l-1", "list_tasks", json!({})),
                tool(
                    "c-2",
                    "create_task",
                    json!({
                        "objective": PEER_OBJECTIVE,
                        "acceptanceCriteria": PEER_CRITERIA,
                        "sourceTaskId": "",
                        "dependsOn": [""],
                    }),
                ),
                ScriptedReply::text("Dispatched the compatibility task behind the search task."),
            ],
        )
        .with_chat_script(
            &dispatch_prompt(PEER_OBJECTIVE, &PEER_CRITERIA),
            vec![ScriptedReply::text(
                "Old configs still load; the pinyin-field constraint is noted.",
            )],
        )
        .with_chat_script(
            PINYIN_ASK,
            vec![
                tool("l-2", "list_tasks", json!({})),
                tool(
                    "s-1",
                    "supplement_task",
                    json!({
                        "taskId": "",
                        "targetRevision": 1,
                        "payload": PINYIN,
                    }),
                ),
                ScriptedReply::text("Supplemented the search task."),
            ],
        )
        .with_chat_script(
            format!(
                "Supplements arrived while the previous run was still working; they are \
                     reproduced below in arrival order. Carry on with them \
                     applied.\n\n---\n{PINYIN}\n"
            )
            .as_str(),
            vec![ScriptedReply::text(
                "Pinyin filtering added with the search work.",
            )],
        )
        .with_chat_script(
            VAGUE_ASK,
            vec![
                tool(
                    "q-1",
                    "ask_user",
                    json!({ "questions": [{
                        "question": QUESTION,
                        "options": ["搜索任务", "兼容性任务"],
                    }] }),
                ),
                ScriptedReply::text("I asked which task the user meant."),
            ],
        )
        .with_chat_script(
            DISCUSSION_ASK,
            vec![ScriptedReply::text(
                "The input box could sit in the header.",
            )],
        )
        .with_reply_hook(fill_task_ids);
    let engine = boot(&fixture, &provider).await;
    run_turn(&engine, &fixture, WARM).await;

    // Turn one: the model dispatches the search task — minted managed,
    // the main agent its creator, at the development ceiling.
    run_turn(&engine, &fixture, SEARCH_ASK).await;
    assert_eq!(records(&fixture).len(), 1, "one task: the search task");
    let search_id = records(&fixture)[0].task_id.clone();
    let search = record(&fixture, &search_id);
    assert!(search.managed, "{search:?}");
    assert_eq!(search.created_by, TaskCreator::MainAgent);
    assert_eq!(search.access, TaskAccess::Development);
    assert_eq!(search.source, TaskSource::Root);
    assert_eq!(search.objective, SEARCH_OBJECTIVE);
    assert_eq!(search.criteria, SEARCH_CRITERIA.map(String::from));
    let checked = wait_task(fixture.data_dir.path(), ROOT, &search_id, |task| {
        task.phase == TaskPhase::PendingCheck && task.outcome.is_some()
    })
    .await;
    assert_eq!(checked.revision, 1, "{checked:?}");

    // The dispatched task's own run: the managed development surface,
    // never the dispatch tools themselves (AC-12).
    let dispatched = request_for(
        &provider,
        &dispatch_prompt(SEARCH_OBJECTIVE, &SEARCH_CRITERIA),
    );
    assert_dispatched_tool_set(&dispatched);

    // An independent discussion the user opened on the side.
    let discussion = create_root_task(&engine, ROOT, "req-discuss", DISCUSSION_ASK)
        .await
        .unwrap();
    let discussion_id = discussion["taskId"].as_str().unwrap().to_owned();
    wait_task(fixture.data_dir.path(), ROOT, &discussion_id, |task| {
        task.phase == TaskPhase::Idle && task.outcome.is_some()
    })
    .await;
    assert!(!record(&fixture, &discussion_id).managed);

    // Turn two: the model reads the managed listing — the discussion is
    // absent from it (只显示平级受管任务) — and dispatches the peer from
    // the search task, naming it source and prerequisite. The peer parks
    // on that prerequisite before any model request of its own.
    run_turn(&engine, &fixture, PEER_ASK).await;
    assert_eq!(
        records(&fixture).len(),
        3,
        "the peer turn minted exactly one task"
    );
    let peer = records(&fixture)
        .into_iter()
        .find(|task| task.task_id != search_id && task.task_id != discussion_id)
        .expect("the peer is registered");
    let peer_id = peer.task_id.clone();
    assert!(peer.managed, "{peer:?}");
    assert_eq!(peer.created_by, TaskCreator::MainAgent);
    assert_eq!(peer.access, TaskAccess::Development);
    assert_eq!(
        peer.source,
        TaskSource::Task {
            task_id: search_id.clone(),
        },
        "{peer:?}"
    );
    assert_eq!(peer.source_revision, 1, "the cut's lineage version");
    assert_eq!(peer.depends_on, vec![search_id.clone()], "{peer:?}");
    let parked = wait_task(fixture.data_dir.path(), ROOT, &peer_id, |task| {
        task.phase == TaskPhase::Waiting
            && matches!(task.waiting_for, Some(TaskWaitReason::Prerequisite { .. }))
    })
    .await;
    assert_eq!(
        parked.waiting_for,
        Some(TaskWaitReason::Prerequisite {
            task_id: search_id.clone(),
        }),
        "{parked:?}"
    );
    assert!(
        provider.requests().iter().all(|request| {
            trailing_text(request).as_deref()
                != Some(dispatch_prompt(PEER_OBJECTIVE, &PEER_CRITERIA).as_str())
        }),
        "the parked peer ran before its prerequisite passed"
    );

    // The listing the model read carried the managed peers alone.
    let listing = listing_texts(&last_request_for(&provider, PEER_ASK));
    assert!(!listing.is_empty(), "the model read a listing");
    assert!(
        listing.iter().any(|text| text.contains(SEARCH_OBJECTIVE)),
        "{listing:?}"
    );
    assert!(
        listing
            .iter()
            .all(|text| !text.contains(DISCUSSION_ASK) && !text.contains(discussion_id.as_str())),
        "the independent discussion leaked into the managed listing: {listing:?}"
    );

    // Turn three: 拼音命中原任务 — while search_id is waiting at its check
    // (and peer_id stays parked on search_id passing), the supplement goes
    // to the ORIGINAL search task (the listing routes it there), no task is
    // minted, and the search task reworks on the same revision with the
    // payload.
    run_turn(&engine, &fixture, PINYIN_ASK).await;
    assert_eq!(records(&fixture).len(), 3, "the pinyin ask created no task");
    let reworked = wait_task(fixture.data_dir.path(), ROOT, &search_id, |task| {
        task.phase == TaskPhase::PendingCheck && task.attempt == 1 && processed(task)
    })
    .await;
    assert_eq!(reworked.revision, 1, "a supplement keeps the revision");
    let drain = drain_request(&provider);
    assert!(
        drain
            .system_prompt
            .as_deref()
            .is_some_and(|prompt| prompt.contains(SEARCH_OBJECTIVE)),
        "the pinyin ran on the search task, not another: {:?}",
        drain.system_prompt
    );
    assert_dispatched_tool_set(&drain);
    assert_eq!(
        record(&fixture, &peer_id).phase,
        TaskPhase::Waiting,
        "rework on the prerequisite must not wake the dependent peer prematurely"
    );

    // The user's check passes the search task; the real acceptCheck
    // dispatch wakes the parked peer, which then runs citing the
    // constraint it inherited from the search task's own conversation.
    task_command(
        &engine,
        ROOT,
        "req-accept",
        json!({
            "kind": "acceptCheck",
            "taskId": search_id,
            "targetRevision": 1,
        }),
    )
    .await
    .unwrap();
    let passed = wait_task(fixture.data_dir.path(), ROOT, &search_id, |task| {
        task.phase == TaskPhase::Passed
    })
    .await;
    assert_eq!(passed.revision, 1, "{passed:?}");
    wait_task(fixture.data_dir.path(), ROOT, &peer_id, |task| {
        task.phase == TaskPhase::PendingCheck && task.outcome.is_some()
    })
    .await;
    let peer_run = request_for(&provider, &dispatch_prompt(PEER_OBJECTIVE, &PEER_CRITERIA));
    assert!(
        common::summarize(&peer_run.messages)
            .iter()
            .any(|message| message.contains(CONSTRAINT)),
        "the peer never read the constraint the search task found: {:?}",
        common::summarize(&peer_run.messages)
    );
    assert_dispatched_tool_set(&peer_run);
    let row = list_row(&engine, &peer_id).await;
    assert_eq!(row["managed"], json!(true), "{row}");
    assert_eq!(row["managedSummary"]["objective"], json!(PEER_OBJECTIVE));

    // Turn four: 含糊要求不写入 — the ambiguous ask is a question card on
    // the main chat, and no record moves.
    let search_inbox_before = record(&fixture, &search_id).inbox;
    let peer_inbox_before = record(&fixture, &peer_id).inbox;
    run_turn(&engine, &fixture, VAGUE_ASK).await;
    assert_eq!(records(&fixture).len(), 3, "the vague ask created no task");
    assert_eq!(
        record(&fixture, &search_id).inbox,
        search_inbox_before,
        "the vague ask wrote into the search task"
    );
    assert_eq!(
        record(&fixture, &peer_id).inbox,
        peer_inbox_before,
        "the vague ask wrote into the peer"
    );
    let transcript = transcript_snapshot(&engine, ROOT).await;
    assert!(
        serde_json::to_string(&transcript)
            .unwrap()
            .contains(QUESTION),
        "the ambiguous ask was not clarified with the user"
    );
}

// ---------------------------------------------------------------------------
// AC-12: a mention of Workflow authorizes nothing; the preview matches
// ---------------------------------------------------------------------------

/// 单纯提及 Workflow 或引用旧工具文本不授权，预览与真实工具清单一致：
/// the turn carries the dispatch surface and never the Workflow tool, the
/// durable queue row carries no workflow authorization, and
/// `PreviewChatContext` advertises exactly the set the real request did.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_dispatch_a_workflow_mention_or_old_text_authorizes_nothing_and_the_preview_matches()
 {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(WARM, vec![ScriptedReply::text(WARM_REPLY)])
        .with_chat_script(
            WORKFLOW_TALK,
            vec![ScriptedReply::text(
                "Nothing was run; the workflow text was a quotation.",
            )],
        );
    let engine = boot(&fixture, &provider).await;
    run_turn(&engine, &fixture, WARM).await;
    run_turn(&engine, &fixture, WORKFLOW_TALK).await;

    assert!(
        records(&fixture).is_empty(),
        "a mention of workflow dispatched nothing: {:?}",
        records(&fixture)
    );
    let request = request_for(&provider, WORKFLOW_TALK);
    for mounted in [
        "list_tasks",
        "create_task",
        "supplement_task",
        "adjust_task",
        "stop_task",
    ] {
        assert!(
            request.tool_names.iter().any(|name| name == mounted),
            "the dispatch surface is missing {mounted}: {:?}",
            request.tool_names
        );
    }
    assert!(
        !request.tool_names.iter().any(|name| name == "Workflow"),
        "a workflow mention mounted the Workflow tool: {:?}",
        request.tool_names
    );
    assert!(
        !common::started_workflow_requested(fixture.data_dir.path(), ROOT),
        "the durable queue row carried workflow authorization"
    );

    // The preview advertises exactly what the real request did.
    let RpcReply::Value(preview) = engine
        .handle(methods::PREVIEW_CHAT_CONTEXT, json!({ "chatId": ROOT }))
        .await
        .unwrap()
    else {
        panic!("PreviewChatContext value");
    };
    let mut preview_tools: Vec<String> = preview["entries"][1]["children"]
        .as_array()
        .expect("the tools group")
        .iter()
        .filter_map(|child| child["name"].as_str().map(str::to_owned))
        .collect();
    preview_tools.sort();
    let mut real_tools = request.tool_names.clone();
    real_tools.sort();
    assert_eq!(
        preview_tools, real_tools,
        "the preview drifted from the real turn"
    );
    assert!(!preview_tools.iter().any(|name| name == "Workflow"));
    for mounted in [
        "list_tasks",
        "create_task",
        "supplement_task",
        "adjust_task",
        "stop_task",
    ] {
        assert!(preview_tools.iter().any(|name| name == mounted));
    }
}

// ---------------------------------------------------------------------------
// AC-09: a direct stop beats the dispatched arrangements
// ---------------------------------------------------------------------------

/// 直接停止后旧动作被拒：用户直接停止运行中的任务后，主 Agent 迟到的
/// 补充留在收件箱里而它排队的运行被丢弃（没有模型请求），再次停止无
/// 处可施；只有用户的明确继续才带着补充把任务送回检查。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_dispatch_a_direct_stop_beats_the_dispatched_arrangements() {
    let observed = Arc::new(Notify::new());
    let finish = Arc::new(Notify::new());
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(WARM, vec![ScriptedReply::text(WARM_REPLY)])
        .with_chat_script(
            TIDY_ASK,
            vec![
                create_call(TIDY_OBJECTIVE, &[]),
                ScriptedReply::text("Dispatched the tidy task."),
            ],
        )
        .with_chat_script(
            &dispatch_prompt(TIDY_OBJECTIVE, &[]),
            vec![ScriptedReply::Cancelling {
                observed: observed.clone(),
                finish: finish.clone(),
            }],
        )
        .with_chat_script(
            STOP_ASK,
            vec![
                tool("l-1", "list_tasks", json!({})),
                tool(
                    "s-1",
                    "supplement_task",
                    json!({
                        "taskId": "",
                        "targetRevision": 1,
                        "payload": KEEP_GOING,
                    }),
                ),
                tool(
                    "c-2",
                    "stop_task",
                    json!({
                        "taskId": "",
                        "targetRevision": 1,
                    }),
                ),
                ScriptedReply::text("The task stays stopped; nothing else was queued."),
            ],
        )
        .with_chat_script(
            format!(
                "Supplements arrived while the previous run was still working; they are \
                     reproduced below in arrival order. Carry on with them \
                     applied.\n\n---\n{KEEP_GOING}\n"
            )
            .as_str(),
            vec![ScriptedReply::text("Examples added.")],
        )
        .with_reply_hook(fill_task_ids);
    let engine = boot(&fixture, &provider).await;
    run_turn(&engine, &fixture, WARM).await;

    run_turn(&engine, &fixture, TIDY_ASK).await;
    assert_eq!(records(&fixture).len(), 1);
    let task_id = records(&fixture)[0].task_id.clone();
    let running = wait_task(fixture.data_dir.path(), ROOT, &task_id, |task| {
        task.phase == TaskPhase::Running
    })
    .await;
    assert_eq!(running.revision, 1);
    // The run is inside its model call — the stop reaches a live turn,
    // never the registration window before it.
    wait_for_task_request(&provider, &dispatch_prompt(TIDY_OBJECTIVE, &[])).await;

    // The user stops the task directly.
    let stopped = task_command(
        &engine,
        ROOT,
        "req-stop",
        json!({ "kind": "stop", "taskId": task_id, "targetRevision": 1 }),
    )
    .await
    .unwrap();
    assert_eq!(stopped["task"]["phase"], json!("stopped"), "{stopped}");
    // The cancel reached the run; its cleanup finishes and the stop
    // settles closed.
    tokio::time::timeout(WAIT, observed.notified())
        .await
        .expect("the stop never reached the running turn");
    finish.notify_one();
    wait_task(fixture.data_dir.path(), ROOT, &task_id, |task| {
        task.phase == TaskPhase::Stopped
    })
    .await;
    let requests_at_stop = provider.requests().len();

    // The main agent's turn: a late supplement and a stop. The supplement
    // is delivered but its queued run is refused — the record stands
    // stopped and no model request goes out for the task; the second
    // stop finds nothing left to stop.
    run_turn(&engine, &fixture, STOP_ASK).await;
    let stopped_record = record(&fixture, &task_id);
    assert_eq!(
        stopped_record.phase,
        TaskPhase::Stopped,
        "{stopped_record:?}"
    );
    // The first run's own instruction was absorbed; only the late
    // supplement stands delivered.
    assert_eq!(
        stopped_record
            .inbox
            .iter()
            .filter(|input| input.state == holt_proto::TaskInputState::Delivered)
            .count(),
        1,
        "{stopped_record:?}"
    );
    assert_eq!(stopped_record.attempt, 0, "{stopped_record:?}");
    assert_eq!(
        stopped_record.attempt, 0,
        "the stop outranks the arrangement: {stopped_record:?}"
    );
    assert!(
        !provider.requests().iter().any(|request| {
            trailing_text(request).is_some_and(|text| text.contains(DRAIN_FRAME))
        }),
        "a supplement delivered after the user's stop ran"
    );

    // Only the user's explicit continue carries the delivered supplement:
    // the drain runs on the task and it returns to the check.
    task_command(
        &engine,
        ROOT,
        "req-continue",
        json!({
            "kind": "continue",
            "taskId": task_id,
            "targetRevision": 1,
            "provider": "openai",
            "model": "openai/gpt-5.4",
        }),
    )
    .await
    .unwrap();
    let continued = wait_task(fixture.data_dir.path(), ROOT, &task_id, |task| {
        task.phase == TaskPhase::PendingCheck && processed(task)
    })
    .await;
    assert_eq!(continued.revision, 1, "{continued:?}");
    let drain = drain_request(&provider);
    assert!(
        drain
            .system_prompt
            .as_deref()
            .is_some_and(|prompt| prompt.contains(TIDY_OBJECTIVE)),
        "the supplement ran on its own task: {:?}",
        drain.system_prompt
    );
    assert_dispatched_tool_set(&drain);
    assert_eq!(
        provider.requests().len(),
        requests_at_stop + 4 + 1,
        "the late supplement caused no extra request"
    );
}

// ---------------------------------------------------------------------------
// adjust_task contract revision, overlap conflict inspection, and mode exclusions
// ---------------------------------------------------------------------------

async fn gate_of(
    engine: &holt_engine::LocalEngine,
    task_id: &str,
    tool_call_id: &str,
) -> Option<Value> {
    let mut messages = common::watch_task_messages(engine, ROOT, task_id).await;
    let frame = next_frame(&mut messages).await;
    for entry in frame["reset"].as_array().unwrap_or(&Vec::new()) {
        for part in entry["parts"].as_array().unwrap_or(&Vec::new()) {
            if part["id"] == tool_call_id {
                return Some(part["gate"].clone());
            }
        }
    }
    None
}

async fn allow_write(
    fixture: &Fixture,
    engine: &holt_engine::LocalEngine,
    task_id: &str,
    tool_call_id: &str,
) {
    let deadline = Instant::now() + WAIT;
    let approval_id = loop {
        wait_task(fixture.data_dir.path(), ROOT, task_id, |task| {
            matches!(task.waiting_for, Some(TaskWaitReason::Approval))
        })
        .await;
        if let Some(gate) = gate_of(engine, task_id, tool_call_id).await
            && gate["state"]["kind"] == json!("pending")
        {
            break gate["id"].as_str().unwrap().to_owned();
        }
        assert!(
            Instant::now() < deadline,
            "the task never asked to approve {tool_call_id}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    engine
        .handle(
            methods::RESOLVE_APPROVAL,
            json!({ "approvalId": approval_id, "verdict": { "kind": "allow" } }),
        )
        .await
        .unwrap();
}

/// Adjusting a managed task waiting at `PendingCheck` bumps its revision,
/// resets rework attempts, voids older review state, and re-queues an execution
/// under the updated contract; stale revisions on subsequent calls are refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_dispatch_adjust_task_updates_contract_and_requeues_check() {
    const ADJUST_ASK: &str = "把搜索改成支持音调模糊匹配。";
    const NEW_OBJECTIVE: &str = "Implement tone-insensitive fuzzy search";
    const NEW_CRITERION: &str = "Matches queries with or without tone marks";
    const STALE_ASK: &str = "再按旧版本改一下。";

    let fixture = Fixture::new();
    let revised_run_prompt = format!(
        "The requirements for this task were adjusted (revision 2). Continue under this updated \
         contract.\n\nObjective: {NEW_OBJECTIVE}\nAcceptance criteria:\n- {NEW_CRITERION}\n\
         Supersede any obsolete expectations from the prior revision, verify cleanly, and report \
         what changed and what remains."
    );
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(WARM, vec![ScriptedReply::text(WARM_REPLY)])
        .with_chat_script(
            SEARCH_ASK,
            vec![
                create_call(SEARCH_OBJECTIVE, &SEARCH_CRITERIA),
                ScriptedReply::text("Dispatched search."),
            ],
        )
        .with_chat_script(
            &dispatch_prompt(SEARCH_OBJECTIVE, &SEARCH_CRITERIA),
            vec![ScriptedReply::text("Initial search ready.")],
        )
        .with_chat_script(
            ADJUST_ASK,
            vec![
                tool("l-1", "list_tasks", json!({})),
                tool(
                    "a-1",
                    "adjust_task",
                    json!({
                        "taskId": "",
                        "targetRevision": 1,
                        "objective": NEW_OBJECTIVE,
                        "acceptanceCriteria": [NEW_CRITERION],
                    }),
                ),
                ScriptedReply::text("Adjusted search to revision 2 and re-queued."),
            ],
        )
        .with_chat_script(
            &revised_run_prompt,
            vec![ScriptedReply::text("Tone-insensitive search implemented.")],
        )
        .with_chat_script(
            STALE_ASK,
            vec![
                tool(
                    "a-stale",
                    "adjust_task",
                    json!({
                        "taskId": "",
                        "targetRevision": 1,
                        "objective": "Obsolete change",
                        "acceptanceCriteria": [],
                    }),
                ),
                ScriptedReply::text("Could not adjust because the task moved to revision 2."),
            ],
        )
        .with_reply_hook(fill_task_ids);
    let engine = boot(&fixture, &provider).await;
    run_turn(&engine, &fixture, WARM).await;

    run_turn(&engine, &fixture, SEARCH_ASK).await;
    let task_id = records(&fixture)[0].task_id.clone();
    wait_task(fixture.data_dir.path(), ROOT, &task_id, |task| {
        task.phase == TaskPhase::PendingCheck && task.outcome.is_some()
    })
    .await;

    run_turn(&engine, &fixture, ADJUST_ASK).await;
    let adjusted = wait_task(fixture.data_dir.path(), ROOT, &task_id, |task| {
        task.revision == 2 && task.phase == TaskPhase::PendingCheck
    })
    .await;
    assert_eq!(adjusted.objective, NEW_OBJECTIVE);
    assert_eq!(adjusted.criteria, vec![NEW_CRITERION.to_owned()]);
    assert_eq!(adjusted.attempt, 0);
    assert_eq!(adjusted.review, None);
    let _revised_req = request_for(&provider, &revised_run_prompt);

    // A stale targetRevision=1 must be refused and leave the revision-2 contract intact.
    run_turn(&engine, &fixture, STALE_ASK).await;
    let still = record(&fixture, &task_id);
    assert_eq!(still.revision, 2);
    assert_eq!(still.objective, NEW_OBJECTIVE);
    let stale_turn = last_request_for(&provider, STALE_ASK);
    let refusal = stale_turn
        .messages
        .iter()
        .filter_map(|msg| match msg {
            holt_core::ai::types::Message::ToolResult(res) => Some(result_text(res)),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        refusal.contains("revision 2, not 1"),
        "expected stale revision refusal: {refusal}"
    );
}

/// Overlapping concurrent file changes produce a persisted conflict recorded on
/// disk; `list_tasks` exposes touched files and undecided conflicts (both sides
/// and diffs) so the main agent checks compatibility or asks the user rather
/// than silently overwriting.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_dispatch_surfaces_touched_files_and_conflicts_for_overlap_ruling() {
    const TASK_A_ASK: &str = "任务A修改 search.rs 实现基础过滤。";
    const TASK_A_OBJ: &str = "Implement base filter in search.rs";
    const TASK_B_ASK: &str = "任务B重排 search.rs 同一段实现排序。";
    const TASK_B_OBJ: &str = "Reorder lines in search.rs";
    const CHECK_OVERLAP_ASK: &str = "检查现在重叠改动是否兼容，不要强行覆盖。";
    const OVERLAP_QUESTION: &str = "search.rs 的两处改动在同一行重叠，要保留哪一方？";

    let fixture = Fixture::new();
    let target = std::path::PathBuf::from(fixture.cwd()).join("src/search.rs");
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    std::fs::write(
        &target,
        "pub fn search() {\n    // base implementation\n}\n",
    )
    .unwrap();
    let abs_target = target.to_string_lossy().into_owned();

    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(WARM, vec![ScriptedReply::text(WARM_REPLY)])
        .with_chat_script(
            TASK_A_ASK,
            vec![
                tool(
                    "c-a",
                    "create_task",
                    json!({ "objective": TASK_A_OBJ, "acceptanceCriteria": [] }),
                ),
                ScriptedReply::text("Started task A."),
            ],
        )
        .with_chat_script(
            &dispatch_prompt(TASK_A_OBJ, &[]),
            vec![
                tool("r-a", "read", json!({ "path": abs_target })),
                tool(
                    "w-a",
                    "edit",
                    json!({
                        "path": abs_target,
                        "oldText": "    // base implementation",
                        "newText": "    // task A filter implementation",
                    }),
                ),
                ScriptedReply::text("Task A finished writing search.rs."),
            ],
        )
        .with_chat_script(
            TASK_B_ASK,
            vec![
                tool(
                    "c-b",
                    "create_task",
                    json!({ "objective": TASK_B_OBJ, "acceptanceCriteria": [] }),
                ),
                ScriptedReply::text("Started task B."),
            ],
        )
        .with_chat_script(
            &dispatch_prompt(TASK_B_OBJ, &[]),
            vec![
                tool("r-b", "read", json!({ "path": abs_target })),
                tool(
                    "w-b",
                    "edit",
                    json!({
                        "path": abs_target,
                        "oldText": "    // base implementation",
                        "newText": "    // task B sort implementation",
                    }),
                ),
                ScriptedReply::text("Task B hit an overlapping change conflict."),
            ],
        )
        .with_chat_script(
            CHECK_OVERLAP_ASK,
            vec![
                tool("l-overlap", "list_tasks", json!({})),
                tool(
                    "q-overlap",
                    "ask_user",
                    json!({ "questions": [{
                        "question": OVERLAP_QUESTION,
                        "options": ["保留任务 A", "应用任务 B"],
                    }] }),
                ),
                ScriptedReply::text("Paused conflict and asked user for ruling."),
            ],
        );
    let engine = boot(&fixture, &provider).await;
    run_turn(&engine, &fixture, WARM).await;

    // Launch Task A until it waits on edit approval (has already read base content).
    run_turn(&engine, &fixture, TASK_A_ASK).await;
    let task_a_id = records(&fixture)[0].task_id.clone();
    wait_task(fixture.data_dir.path(), ROOT, &task_a_id, |task| {
        matches!(task.waiting_for, Some(TaskWaitReason::Approval))
    })
    .await;

    // Launch Task B while Task A is paused on approval: Task B ALSO reads the
    // unchanged base file and parks on its edit approval.
    run_turn(&engine, &fixture, TASK_B_ASK).await;
    let task_b_id = records(&fixture)
        .into_iter()
        .find(|t| t.task_id != task_a_id)
        .expect("task B registered")
        .task_id;
    wait_task(fixture.data_dir.path(), ROOT, &task_b_id, |task| {
        matches!(task.waiting_for, Some(TaskWaitReason::Approval))
    })
    .await;

    // Approve Task A first so its edit lands on disk and enters EvidenceStore,
    // then approve Task B so its overlapping edit hits a real conflict.
    allow_write(&fixture, &engine, &task_a_id, "w-a").await;
    wait_task(fixture.data_dir.path(), ROOT, &task_a_id, |task| {
        task.phase == TaskPhase::PendingCheck && task.outcome.is_some()
    })
    .await;
    allow_write(&fixture, &engine, &task_b_id, "w-b").await;
    wait_task(fixture.data_dir.path(), ROOT, &task_b_id, |task| {
        task.phase == TaskPhase::PendingCheck && task.outcome.is_some()
    })
    .await;

    // Now the main agent runs `list_tasks`, receives touched files + conflict
    // sides & diffs, and escalates to the user via `ask_user` without overwriting.
    run_turn(&engine, &fixture, CHECK_OVERLAP_ASK).await;
    let listing = listing_texts(&last_request_for(&provider, CHECK_OVERLAP_ASK));
    assert!(
        listing
            .iter()
            .any(|text| text.contains("touched files:") && text.contains("search.rs")),
        "missing touched files in listing: {listing:?}"
    );
    assert!(
        listing.iter().any(
            |text| text.contains("undecided overlapping change conflict")
                && text.contains(&task_a_id)
                && text.contains(&task_b_id)
        ),
        "missing conflict details in listing: {listing:?}"
    );
    let transcript = transcript_snapshot(&engine, ROOT).await;
    assert!(
        serde_json::to_string(&transcript)
            .unwrap()
            .contains(OVERLAP_QUESTION),
        "conflict was not escalated to user"
    );
    // File on disk kept Task A's change rather than silently overwriting.
    let on_disk = std::fs::read_to_string(&target).unwrap();
    assert!(on_disk.contains("task A filter"), "{on_disk}");
    assert!(!on_disk.contains("task B sort"), "{on_disk}");
}

/// Real non-ordinary modes (`EnterPlanMode`, `EnterProviderMode`, explicit
/// `/workflow` request) never mount the dispatch surface in either actual model
/// requests or `PreviewChatContext`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orchestration_dispatch_mode_exclusions_withhold_tools_in_real_turns_and_previews() {
    const PLAN_ASK: &str = "在 Plan 模式下讨论方案。";
    const PROVIDER_ASK: &str = "在 Provider 模式下发一个问题。";
    const WF_ASK: &str = "运行显式 workflow 脚本。";

    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(Vec::new())
        .with_chat_script(WARM, vec![ScriptedReply::text(WARM_REPLY)])
        .with_chat_script(PLAN_ASK, vec![ScriptedReply::text("Plan mode reply.")])
        .with_chat_script(
            PROVIDER_ASK,
            vec![ScriptedReply::text("Provider mode reply.")],
        )
        .with_chat_script(
            &format!("{WF_ASK}\n\n{}", holt_proto::WORKFLOW_BLOCK_HEADER),
            vec![ScriptedReply::text("Workflow turn done.")],
        );
    let engine = boot(&fixture, &provider).await;
    run_turn(&engine, &fixture, WARM).await;

    let preview_tools = |val: &Value| -> Vec<String> {
        val["entries"][1]["children"]
            .as_array()
            .expect("tools group")
            .iter()
            .filter_map(|child| child["name"].as_str().map(str::to_owned))
            .collect()
    };
    let dispatch_set = [
        "list_tasks",
        "create_task",
        "supplement_task",
        "adjust_task",
        "stop_task",
    ];

    // 1. Plan Mode excludes dispatch tools in both preview and real turn.
    engine
        .handle(methods::ENTER_PLAN_MODE, json!({ "chatId": ROOT }))
        .await
        .unwrap();
    let RpcReply::Value(plan_preview) = engine
        .handle(methods::PREVIEW_CHAT_CONTEXT, json!({ "chatId": ROOT }))
        .await
        .unwrap()
    else {
        panic!("preview value");
    };
    for forbidden in dispatch_set {
        assert!(!preview_tools(&plan_preview).iter().any(|n| n == forbidden));
    }
    run_turn(&engine, &fixture, PLAN_ASK).await;
    let plan_req = request_for(&provider, PLAN_ASK);
    for forbidden in dispatch_set {
        assert!(!plan_req.tool_names.iter().any(|n| n == forbidden));
    }
    engine
        .handle(methods::EXIT_PLAN_MODE, json!({ "chatId": ROOT }))
        .await
        .unwrap();

    // 2. Provider Mode excludes dispatch tools in both preview and real turn.
    engine
        .handle(methods::ENTER_PROVIDER_MODE, json!({ "chatId": ROOT }))
        .await
        .unwrap();
    let RpcReply::Value(prov_preview) = engine
        .handle(methods::PREVIEW_CHAT_CONTEXT, json!({ "chatId": ROOT }))
        .await
        .unwrap()
    else {
        panic!("preview value");
    };
    for forbidden in dispatch_set {
        assert!(!preview_tools(&prov_preview).iter().any(|n| n == forbidden));
    }
    run_turn(&engine, &fixture, PROVIDER_ASK).await;
    let prov_req = request_for(&provider, PROVIDER_ASK);
    for forbidden in dispatch_set {
        assert!(!prov_req.tool_names.iter().any(|n| n == forbidden));
    }
    engine
        .handle("ExitProviderMode", json!({ "chatId": ROOT }))
        .await
        .unwrap();

    // 3. Explicit /workflow turn mounts Workflow and excludes all dispatch tools.
    let (_, mut sessions) = common::subscribe(&engine, ROOT).await;
    common::run_workflow_prompt(&engine, ROOT, &fixture.cwd(), WF_ASK).await;
    common::wait_for_session_status(&mut sessions, ROOT, "working").await;
    wait_for_chat_status(&engine, ROOT, "idle").await;
    let wf_req = request_for(
        &provider,
        &format!("{WF_ASK}\n\n{}", holt_proto::WORKFLOW_BLOCK_HEADER),
    );
    assert!(wf_req.tool_names.iter().any(|n| n == "Workflow"));
    for forbidden in dispatch_set {
        assert!(!wf_req.tool_names.iter().any(|n| n == forbidden));
    }
}
