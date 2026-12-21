//! Busy-time independent short reply (dynamic-orchestration §3.4, task 30):
//! while the main execution channel is busy, an ordinary send gets a
//! dedicated, read-only reply running beside the main Turn — it reads the
//! main chat's safe History snapshot, the current work, and the managed
//! task summaries, mounts only the restricted dispatch tools, uses the
//! root model through the existing guarded transport, cancels
//! independently, and books its metered calls to the root ledger.
//!
//! The reply never writes the main chat's History or occupies its
//! execution lock or task slots. Its ordered exchange and executed actions
//! are persisted as one timeline record (task 31) that the next complete
//! main request absorbs; a failed record is visible and retryable under
//! the same requestId, and a settled one replays without another model
//! call.

use std::sync::{Arc, Mutex};

use holt_core::agent::types::AgentMessage;
use holt_core::ai::types::AssistantContent;
use holt_proto::ReasoningLevel;
use holt_rpc::orchestration::{SendMessageDestination, TimelineAction};
use holt_rpc::{RpcError, methods};

use crate::agent::{AgentRun, AgentRuntime, ChatRuntime, TurnEnd, run_agent_command};
use crate::orchestration::runtime::TaskRunParams;
use crate::orchestration::store::TaskCollection;
use crate::orchestration::timeline;
use crate::skills::Catalog;
use holt_rpc::orchestration::TimelineRecordStatus;

/// What a busy-time reply runtime carries into its system prompt: the
/// owning main chat, its timeline record, and a bounded summary of the
/// work in flight captured at reply start.
pub(crate) struct BusyReplyLink {
    pub(crate) root_chat_id: String,
    pub(crate) work_summary: String,
}

/// Validate that a `SendChatMessage` request is an ordinary message: a
/// scripted authorization on a short reply is refused, never silently
/// ignored (task 30 acceptance).
pub(crate) fn validate_ordinary_request(request: &holt_proto::RunRequest) -> Result<(), RpcError> {
    if request.prompt.trim().is_empty() {
        return Err(RpcError::BadParams("prompt must not be empty".into()));
    }
    if request.workflow_requested {
        return Err(RpcError::BadParams(
            "SendChatMessage accepts ordinary messages only; scripted Workflow authorization \
             must use its dedicated slash entry"
                .into(),
        ));
    }
    Ok(())
}

/// Live handle for one driving busy reply, so delete/quit can cancel it
/// and `RetryTurnNow` can wake its retry backoff.
pub(crate) struct ActiveBusyReply {
    pub(crate) root_chat_id: String,
    pub(crate) cancel: tokio_util::sync::CancellationToken,
    pub(crate) chat: Mutex<Option<Arc<ChatRuntime>>>,
}

impl ActiveBusyReply {
    fn new(root_chat_id: String) -> Self {
        Self {
            root_chat_id,
            cancel: tokio_util::sync::CancellationToken::new(),
            chat: Mutex::new(None),
        }
    }
}

pub(crate) fn cancel_root_busy_replies(runtime: &AgentRuntime, root_chat_id: &str) {
    let tokens: Vec<_> = runtime
        .busy_replies
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .values()
        .filter(|entry| entry.root_chat_id == root_chat_id)
        .map(|entry| entry.cancel.clone())
        .collect();
    for token in tokens {
        token.cancel();
    }
}

pub(crate) fn cancel_all_busy_replies(runtime: &AgentRuntime) {
    let tokens: Vec<_> = runtime
        .busy_replies
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .values()
        .map(|entry| entry.cancel.clone())
        .collect();
    for token in tokens {
        token.cancel();
    }
}

pub(crate) fn retry_busy_reply_now(
    runtime: &AgentRuntime,
    root_chat_id: &str,
    retry_id: u64,
) -> bool {
    let chats: Vec<_> = runtime
        .busy_replies
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .values()
        .filter(|entry| entry.root_chat_id == root_chat_id)
        .filter_map(|entry| {
            entry
                .chat
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone()
        })
        .collect();
    chats.into_iter().any(|chat| chat.retry_now(retry_id))
}

struct BusyReplyReservation {
    runtime: Arc<AgentRuntime>,
    record_id: String,
    active: bool,
}

impl Drop for BusyReplyReservation {
    fn drop(&mut self) {
        if self.active {
            self.runtime
                .busy_replies
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .remove(&self.record_id);
        }
    }
}

struct BusyReplyFailure {
    message: String,
    kind: &'static str,
    actions: Vec<TimelineAction>,
}

/// Start (or replay) the busy reply for a recorded send. The caller has
/// already persisted the send's destination; this function owns the
/// timeline row's lifecycle:
/// - an existing completed/superseded record replays with no model call;
/// - an existing pending record still running replays with no model call;
/// - an existing pending record with no live driver (restart) becomes a
///   visible `interrupted` failure instead of silently re-running;
/// - an existing failed record retries under the same record identity.
pub(crate) async fn start_busy_reply(
    service: crate::EngineService,
    root_chat_id: String,
    request_id: String,
    request: holt_proto::RunRequest,
    params: TaskRunParams,
    cwd: String,
) -> Result<String, RpcError> {
    let runtime = service.runtime.clone();
    let collection = service
        .runtime
        .task_collection(&root_chat_id)
        .map_err(|error| RpcError::Failed(error.to_string()))?;
    let record_id = timeline::busy_record_id(&request_id);
    // Reserve the slot before inspecting or creating the record so two racing
    // calls for one requestId never both see `Failed` or `!existed` and spawn
    // duplicate model runs.
    let active = Arc::new(ActiveBusyReply::new(root_chat_id.clone()));
    {
        let mut running = runtime
            .busy_replies
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if running.contains_key(&record_id) {
            return Ok(record_id);
        }
        running.insert(record_id.clone(), active.clone());
    }
    let mut reservation = BusyReplyReservation {
        runtime: runtime.clone(),
        record_id: record_id.clone(),
        active: true,
    };
    let existed = collection
        .timeline_record(&record_id)
        .map_err(|error| RpcError::Failed(error.to_string()))?
        .is_some();
    let at = chrono::Utc::now().timestamp_millis();
    let record = timeline::begin_busy_record(&collection, &request_id, &request, at)
        .map_err(|error| RpcError::Failed(error.to_string()))?;
    match record.status {
        TimelineRecordStatus::Completed | TimelineRecordStatus::Superseded => {
            return Ok(record.id);
        }
        TimelineRecordStatus::Pending if existed => {
            // We hold the unique in-process reservation for this record id, so
            // a pending row on disk came from a previous process and has no
            // live driver: nothing re-executes on its own (§3.2, §3.4). The
            // failure is visible and a fresh retry can continue under this id.
            timeline::fail_busy_record(
                &collection,
                &record.id,
                "The busy-time reply was interrupted when the app closed; retry to try again.",
                "interrupted",
                Vec::new(),
            )
            .map_err(|error| RpcError::Failed(error.to_string()))?;
            return Ok(record.id);
        }
        TimelineRecordStatus::Pending => {}
        TimelineRecordStatus::Failed => {
            // Retry under the same record id/fingerprint (already checked
            // by the send route record) — reset to pending and run again.
            timeline::mark_busy_pending(&collection, &record.id)
                .map_err(|error| RpcError::Failed(error.to_string()))?;
        }
    }
    reservation.active = false;
    let record_id_for_task = record.id.clone();
    let runtime_for_task = runtime.clone();
    let service_for_task = service.clone();
    let cancel_for_task = active.cancel.clone();
    tokio::spawn(async move {
        let outcome = run_busy_reply(
            runtime_for_task.clone(),
            collection.clone(),
            root_chat_id.clone(),
            record_id_for_task.clone(),
            request,
            params,
            cwd,
            active,
            cancel_for_task,
        )
        .await;
        if let Err(failure) = outcome {
            let _ = timeline::fail_busy_record(
                &collection,
                &record_id_for_task,
                &failure.message,
                failure.kind,
                failure.actions,
            );
        }
        runtime_for_task
            .busy_replies
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&record_id_for_task);
        // The main work may have ended while this reply was still running
        // (task 31: 主工作已结束时补充仍能启动后续处理): if settled
        // timeline records wait unconsumed, start the follow-up main request
        // that absorbs them.
        service_for_task
            .continue_main_after_timeline(&root_chat_id)
            .await;
    });
    Ok(record.id)
}

/// One busy reply's whole model run. The ephemeral ChatRuntime starts from
/// the main chat's complete snapshot (no half-written tool calls), never
/// touches the main documents, and is marked non-main so no Session,
/// title, Goal, Routine, or terminal event sees it.
#[allow(clippy::too_many_arguments)]
async fn run_busy_reply(
    runtime: Arc<AgentRuntime>,
    collection: Arc<TaskCollection>,
    root_chat_id: String,
    record_id: String,
    request: holt_proto::RunRequest,
    params: TaskRunParams,
    cwd: String,
    active: Arc<ActiveBusyReply>,
    cancel: tokio_util::sync::CancellationToken,
) -> Result<(), BusyReplyFailure> {
    let fail =
        |message: String, kind: &'static str, actions: Vec<TimelineAction>| BusyReplyFailure {
            message,
            kind,
            actions,
        };
    let Some(main_chat) = runtime.live_chat(&root_chat_id) else {
        return Err(fail(
            "the main chat is no longer registered".into(),
            "model",
            Vec::new(),
        ));
    };
    let (permission_mode, _config) = {
        let chats = runtime
            .chats
            .read()
            .unwrap_or_else(|error| error.into_inner());
        let row = chats
            .iter()
            .find(|row| row.id == root_chat_id)
            .ok_or_else(|| {
                fail(
                    "the main chat is not registered".into(),
                    "model",
                    Vec::new(),
                )
            })?;
        (
            row.config
                .as_ref()
                .map(|config| config.permission_mode)
                .unwrap_or_default(),
            row.config.clone(),
        )
    };
    // The safe snapshot: the main chat's effective History replayed under
    // its persistence lock, paired/trimmed by the same extraction side
    // chats use — no half-written tool call, no pending approval — plus any
    // earlier settled timeline records not yet absorbed by the main Turn.
    let captured = crate::orchestration::snapshot::capture_chat(&main_chat)
        .map_err(|error| fail(error.to_string(), "model", Vec::new()))?;
    let mut background = if captured.is_empty() {
        Vec::new()
    } else {
        crate::orchestration::snapshot::extract(
            captured,
            holt_proto::TaskSource::Root,
            params.model.context_window,
        )
        .messages
    };
    background.extend(timeline::pending_messages(&collection));
    let work_summary = work_summary(&runtime, &root_chat_id, &collection, &main_chat);
    let mut reply_chat = ChatRuntime::new();
    let history_base = background.len();
    *reply_chat
        .history
        .write()
        .unwrap_or_else(|error| error.into_inner()) = background;
    *reply_chat
        .cancel
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(cancel.clone());
    reply_chat.busy_reply = Some(Arc::new(BusyReplyLink {
        root_chat_id: root_chat_id.clone(),
        work_summary,
    }));
    let reply_chat = Arc::new(reply_chat);
    *active
        .chat
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(reply_chat.clone());
    // The dispatch tools a busy reply may call need the root model pieces
    // resolved at send time; the runtime keeps no providers adapter, so
    // the capability rides the link via the static tool handle created in
    // assembly using the model/key from the run itself.
    let timestamp = chrono::Utc::now().timestamp_millis();
    let end = run_agent_command(AgentRun {
        runtime: runtime.clone(),
        chat_id: root_chat_id.clone(),
        chat: reply_chat.clone(),
        prompt: request.prompt.clone(),
        cwd,
        reasoning: params.reasoning,
        model: params.model.clone(),
        api_key: params.api_key.clone(),
        timestamp,
        cancel,
        skills: params.skills.clone(),
        invocation: Vec::new(),
        permission_mode,
        plan_mode: false,
        provider_mode: false,
        search_backend: None,
        providers: None,
        attribution: None,
        stream_fn: runtime.stream_fn.clone(),
        resume: false,
        workflow_requested: false,
        dispatch: true,
        background: Vec::new(),
    })
    .await;
    let usage = std::mem::take(
        &mut *reply_chat
            .usage_pending
            .lock()
            .unwrap_or_else(|error| error.into_inner()),
    );
    crate::usage::book_auxiliary_usage(
        &runtime,
        &root_chat_id,
        crate::usage::UsageKind::BusyReply,
        None,
        Some(&record_id),
        usage,
    );
    let (answer, actions) = reply_result(&reply_chat, history_base);
    match end {
        TurnEnd::Succeeded => {
            if answer.trim().is_empty() {
                return Err(fail(
                    "the busy-time reply ended without any content".into(),
                    "model",
                    actions,
                ));
            }
            timeline::complete_busy_record(&collection, &record_id, &answer, actions.clone())
                .map_err(|error| fail(error.to_string(), "model", actions))?;
            Ok(())
        }
        TurnEnd::Interrupted => Err(fail(
            "the busy-time reply was cancelled".into(),
            "interrupted",
            actions,
        )),
        TurnEnd::Failed { reason } => Err(fail(reason, "model", actions)),
    }
}

/// The reply text and the actions the restricted dispatch tools executed
/// in this run, extracted from the ephemeral History (call → result).
fn reply_result(chat: &ChatRuntime, history_base: usize) -> (String, Vec<TimelineAction>) {
    let history = chat
        .history
        .read()
        .unwrap_or_else(|error| error.into_inner());
    let mut answer = String::new();
    let mut calls: Vec<(String, String, serde_json::Map<String, serde_json::Value>)> = Vec::new();
    let mut results: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    // Only the messages this reply produced (the seeded main snapshot ahead
    // of `history_base` already contains the main Turn's own tool calls —
    // they are context, never actions this reply executed).
    for message in history.iter().skip(history_base) {
        match message {
            AgentMessage::Assistant(assistant) => {
                let mut text = Vec::new();
                for block in &assistant.content {
                    match block {
                        AssistantContent::Text(part) => text.push(part.text.clone()),
                        AssistantContent::ToolCall(call) => {
                            calls.push((
                                call.id.clone(),
                                call.name.clone(),
                                call.arguments.clone(),
                            ));
                        }
                        AssistantContent::Thinking(_) => {}
                    }
                }
                let joined = text.join("\n");
                if !joined.trim().is_empty() {
                    answer = joined;
                }
            }
            AgentMessage::ToolResult(result) => {
                if result.is_error {
                    continue;
                }
                let text = result
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        holt_core::ai::types::BlockContent::Text(text) => Some(text.text.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                results.insert(result.tool_call_id.clone(), text);
            }
            _ => {}
        }
    }
    let actions = calls
        .into_iter()
        .filter_map(|(id, tool, arguments)| {
            let result = results.get(&id).cloned()?;
            let task_id = extract_task_id(&arguments, &result);
            let summary = summarize_action(&tool, &arguments, &result);
            Some(TimelineAction {
                tool,
                summary,
                task_id,
                request_id: Some(id),
            })
        })
        .collect();
    (answer, actions)
}

fn summarize_action(
    tool: &str,
    arguments: &serde_json::Map<String, serde_json::Value>,
    result: &str,
) -> String {
    let first_line = result
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .trim();
    let key = match tool {
        "create_task" | "adjust_task" => "objective",
        "supplement_task" => "payload",
        _ => "taskId",
    };
    let detail = arguments
        .get(key)
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim();
    let mut text = if first_line.is_empty() {
        format!("{tool}: {detail}")
    } else if tool == "supplement_task" && !detail.is_empty() && !first_line.contains(detail) {
        format!("{first_line} Requirement: {detail}")
    } else if (tool == "create_task" || tool == "adjust_task")
        && !detail.is_empty()
        && !first_line.contains(detail)
    {
        format!("{first_line} Objective: {detail}")
    } else {
        first_line.to_string()
    };
    if text.chars().count() > 320 {
        text = text.chars().take(320).collect();
    }
    text
}

fn extract_task_id(
    arguments: &serde_json::Map<String, serde_json::Value>,
    result: &str,
) -> Option<String> {
    if let Some(id) = arguments.get("taskId").and_then(serde_json::Value::as_str)
        && !id.trim().is_empty()
    {
        return Some(id.trim().to_string());
    }
    for token in result.split(|c: char| !(c.is_ascii_hexdigit() || c == '-')) {
        let bytes = token.as_bytes();
        if token.len() == 36
            && bytes[8] == b'-'
            && bytes[13] == b'-'
            && bytes[18] == b'-'
            && bytes[23] == b'-'
        {
            return Some(token.to_string());
        }
    }
    None
}

/// The bounded "current work" block the prompt carries: the main chat's
/// queue state and the managed task summaries — never an independent
/// discussion's text.
fn work_summary(
    runtime: &AgentRuntime,
    root_chat_id: &str,
    collection: &TaskCollection,
    main_chat: &ChatRuntime,
) -> String {
    let mut text = String::new();
    let driver_running = runtime.live_chat(root_chat_id).is_some_and(|chat| {
        chat.driver_running
            .load(std::sync::atomic::Ordering::Acquire)
    });
    {
        let queue = main_chat
            .queue
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let snapshot = queue.snapshot();
        text.push_str(&format!(
            "- Main channel: {}\n",
            if snapshot.active_message_id.is_some()
                || snapshot.paused
                || !snapshot.pending.is_empty()
                || driver_running
            {
                format!(
                    "busy (active message {}, {} queued, paused: {})",
                    snapshot.active_message_id.as_deref().unwrap_or("none"),
                    snapshot.pending.len(),
                    snapshot.paused
                )
            } else {
                "idle".to_string()
            }
        ));
    }
    if driver_running {
        text.push_str("- The main Turn is preparing or running.\n");
    }
    let tasks = collection.snapshot().tasks;
    let managed: Vec<_> = tasks.iter().filter(|task| task.managed).collect();
    if managed.is_empty() {
        text.push_str("- Managed tasks: none.\n");
    } else {
        text.push_str("- Managed tasks:\n");
        for task in managed {
            let phase = crate::orchestration::snapshot::phase_word(task.phase);
            let wait = task
                .waiting_for
                .as_ref()
                .map(|reason| format!(", waiting: {reason:?}"))
                .unwrap_or_default();
            text.push_str(&format!(
                "  - “{}” (id `{}`): {}, revision {}, attempt {}{}\n",
                task.title, task.task_id, phase, task.revision, task.attempt, wait
            ));
            text.push_str(&format!("    objective: {}\n", task.objective));
            for criterion in &task.criteria {
                text.push_str(&format!("    criterion: {criterion}\n"));
            }
        }
    }
    let waiting: Vec<_> = tasks
        .iter()
        .filter(|task| !task.managed && !task.phase.is_at_rest())
        .collect();
    if !waiting.is_empty() {
        text.push_str(&format!(
            "- {} independent discussion(s) are in flight (contents private).\n",
            waiting.len()
        ));
    }
    text
}

/// The busy-reply system prompt: a read-only short reply with the restricted
/// dispatch surface, the safe main-chat snapshot already in History, and
/// the current work summary.
pub(crate) async fn system_prompt(
    reply: &BusyReplyLink,
    cwd: &str,
    catalog: &Catalog,
    context_window: Option<u64>,
    unadvertised: &[String],
) -> String {
    let mut prompt = format!(
        "You are Holt, answering the user in the main chat while its main execution channel is \
busy. This is a short, independent reply: answer from the conversation snapshot above and the \
work summary below, clarify when the aim is unclear, and use the limited task dispatch tools to \
route new work, supplement, adjust, or stop managed tasks. You cannot read or write files, run \
commands, delegate, use workflows, or change the main chat's own execution. Never claim an \
action you did not call a tool for; do not repeat an action already listed as executed.\n\n\
## Current work at reply start\n\n{}\n\
## Workspace\n\nWorking directory: {cwd}\n",
        reply.work_summary
    );
    crate::agent::append_workspace_instructions(&mut prompt, cwd).await;
    let skills_block = crate::skills::skills_block_for_context_window(
        &catalog.winners,
        context_window,
        unadvertised,
    );
    if !skills_block.is_empty() {
        prompt.push_str("\n\n");
        prompt.push_str(&skills_block);
    }
    prompt
}

/// Ensure the `busy_replies` in-flight map type stays wired to the RPC layer.
#[allow(dead_code)]
type RunningReplies = Arc<Mutex<std::collections::HashMap<String, Arc<ActiveBusyReply>>>>;

#[allow(dead_code)]
const _: Option<&str> = Some(methods::SEND_CHAT_MESSAGE);
#[allow(dead_code)]
const _: Option<ReasoningLevel> = None;
#[allow(dead_code)]
const _: Option<SendMessageDestination> = None;
