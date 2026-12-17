//! The reusable-context snapshot (dynamic-orchestration tech design §3.3):
//! what a task's executor inherits from its source, and what it must never.
//!
//! [`extract`] turns a captured effective History into the immutable
//! starting background a task is created with — the bytes
//! [`crate::orchestration::store::TaskCollection::create_task`] stores as
//! `tasks/<taskId>/background.json`. The background is written once at
//! creation and never rewritten; the task's later turns read its own
//! History and never re-copy it. The captured sequence is the source's
//! model-facing History — the post-compaction effective sequence — replayed
//! from the source's persisted record under the source's persistence lock
//! ([`ChatRuntime::capture_history`]), so a source paused mid-run
//! contributes everything completed so far and none of what is still in
//! flight. Reading the model-facing History is deliberate and
//! engine-internal: the cross-chat `read_chat` tool's transcript-only rule
//! (ADR-agents-read-chats-through-validated-chat-links) constrains what a
//! MODEL may read about another chat, not what the engine assembles as a
//! new task's inherited input, which the design defines as the effective
//! History.
//!
//! What rides along: complete tool-call and result pairs, a compacted
//! source's summary, and the newest instructions and conclusions. What
//! never does — each by structure, not by content filtering:
//!
//! - an unanswered tool call (a pending approval, an in-flight command) is
//!   dropped from its assistant message and replaced by a short state note,
//!   so no suspended call, approval, or script authorization is copied and
//!   nothing suspended can be replayed;
//! - the tool-intent journal and its recovery cursors: replay keeps the
//!   intents out of the message sequence, and the background carries
//!   messages only;
//! - session grants, workflow authorizations, and credentials: keys travel
//!   the request layer, never chat text, and the background carries
//!   conversation messages and nothing else.
//!
//! After the capture is taken (the lock released), the background is
//! trimmed to the executor's context window: a leading compaction summary
//! stays pinned (it stands in for the constraints compacted away, provided
//! per the existing summary), the newest messages stay, the cut never
//! starts on a tool result so pairs survive, and the cut is recorded as a
//! notice. An empty source is flagged in the notices too — never silently
//! started as a blank task.
//!
//! [`extract`] is source-agnostic. The main-chat capture and the legacy
//! child capture live here; a task-source capture takes its source's record
//! the same way and calls the same extraction.

use std::collections::HashSet;

use holt_core::agent::harness::compaction::compaction::{
    DEFAULT_COMPACTION_SETTINGS, estimate_context_tokens,
};
use holt_core::agent::types::AgentMessage;
use holt_core::ai::types::{AssistantContent, RoleUser, UserContent, UserMessage};
use serde::{Deserialize, Serialize};

use holt_proto::TaskSource;

use crate::agent::{AgentRuntime, ChatRuntime};
use crate::history::{self, history_assistant};

/// Why a source's context could not be captured or shaped.
#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    /// An id that would build a history path was not path-safe. Refused
    /// before anything is read.
    #[error("{kind} {id:?} is not path-safe; refusing to build a history path from it")]
    PathUnsafe { kind: &'static str, id: String },
    /// The source's History record could not be replayed (unreadable
    /// header, unknown format version). Nothing is written. `record` names
    /// which record refused.
    #[error("the {record} history could not be replayed: {reason}")]
    Unreadable {
        record: &'static str,
        reason: String,
    },
    /// A legacy child record holds no conversation at all: a continuation
    /// would be a blank task wearing the record's identity, so it refuses
    /// instead of starting one silently.
    #[error("the legacy child record holds no conversation to inherit")]
    EmptySource,
    /// The source is gone or was never here: a main chat that is no longer
    /// registered (deleted, or never created). Distinct from an empty
    /// source — there is nothing to capture FROM, let alone inherit.
    #[error("the main chat {0} is not registered; its context cannot be inherited")]
    SourceGone(String),
    /// A main chat holds no conversation yet: a side chat opened before the
    /// first message would be a blank task wearing the chat's context, so
    /// it refuses instead of starting one silently.
    #[error("the main chat {0} holds no conversation to inherit yet")]
    EmptyRoot(String),
    /// The background document could not be encoded. Not reachable with
    /// the owned types; carried so the caller sees a real error shape.
    #[error("the background document could not be encoded: {0}")]
    Encode(String),
}

/// Capture a live main chat's effective History under the chat's own
/// persistence lock — the consistent capture point the design names. The
/// chat is only read; a deleted chat reads empty (deleting a root with a
/// live collection is fenced in the lifecycle slice's `fence_root`, not
/// here).
pub(crate) fn capture_chat(chat: &ChatRuntime) -> Result<Vec<AgentMessage>, CaptureError> {
    chat.capture_history()
        .map_err(|reason| CaptureError::Unreadable {
            record: "chat",
            reason,
        })
}

/// Capture a settled legacy child's effective History from its own
/// document under the parent chat's subagent records — strictly read-only:
/// the original record is never repaired, appended, or rewritten (the
/// original calls' results are frozen history). The child is settled by
/// the time it reaches here (the eligibility check refuses running ones),
/// so its document no longer changes; the tolerant replay absorbs any
/// crash-truncated tail the same way the child's own next Turn would.
pub fn capture_legacy_child(
    data_dir: &std::path::Path,
    root_chat_id: &str,
    doc_id: &str,
) -> Result<Vec<AgentMessage>, CaptureError> {
    if !crate::store::id_is_path_safe(root_chat_id) {
        return Err(CaptureError::PathUnsafe {
            kind: "root chat id",
            id: root_chat_id.to_string(),
        });
    }
    // The doc id names its parent and an engine-minted UUID; anything else
    // was never a child record here.
    if crate::subagents::parent_id(doc_id).is_none() {
        return Err(CaptureError::PathUnsafe {
            kind: "legacy document id",
            id: doc_id.to_string(),
        });
    }
    let dir = crate::subagents::directory(data_dir, root_chat_id);
    let Some(path) = history::history_path(&dir, doc_id) else {
        return Err(CaptureError::PathUnsafe {
            kind: "legacy document id",
            id: doc_id.to_string(),
        });
    };
    history::replay_at(&path)
        .map(|replayed| replayed.messages)
        .map_err(|reason| CaptureError::Unreadable {
            record: "legacy child",
            reason,
        })
}

/// The immutable background bytes of a legacy continuation: capture the
/// settled child's record, extract the reusable context, and encode it for
/// [`crate::orchestration::store::TaskCollection::create_task`]'s
/// `background` argument. A record with no conversation refuses — a blank
/// continuation must not start silently.
pub(crate) fn legacy_background(
    runtime: &AgentRuntime,
    root_chat_id: &str,
    doc_id: &str,
    context_window: u64,
) -> Result<Vec<u8>, CaptureError> {
    let captured = capture_legacy_child(&runtime.data_dir, root_chat_id, doc_id)?;
    if captured.is_empty() {
        return Err(CaptureError::EmptySource);
    }
    let source = TaskSource::LegacyChild {
        doc_id: doc_id.to_owned(),
    };
    extract(captured, source, context_window)
        .to_json()
        .map_err(CaptureError::Encode)
}

/// The immutable background bytes of a root-source side chat
/// (dynamic-orchestration task 13): capture the main chat's effective
/// History under its persistence lock, extract the reusable context, and
/// encode it for [`crate::orchestration::store::TaskCollection::create_task`]'s
/// `background` argument. The main chat is only ever read — a Turn
/// running while this captures contributes everything completed so far
/// and none of what is in flight (the pairing drops an unanswered call
/// and notes it, so no suspended command is ever replayed). The three
/// refusals stay distinct for the caller: the source is gone
/// ([`CaptureError::SourceGone`]), the source holds no conversation yet
/// ([`CaptureError::EmptyRoot`]), or the record could not be replayed.
pub(crate) fn root_background(
    runtime: &AgentRuntime,
    root_chat_id: &str,
    context_window: u64,
) -> Result<Vec<u8>, CaptureError> {
    // live_chat, never chat: the registry check sits inside the cache
    // lock, so an unregistered or deleted root resolves to nothing
    // without a runtime being inserted for it.
    let Some(chat) = runtime.live_chat(root_chat_id) else {
        return Err(CaptureError::SourceGone(root_chat_id.to_owned()));
    };
    let captured = capture_chat(&chat)?;
    if captured.is_empty() {
        return Err(CaptureError::EmptyRoot(root_chat_id.to_owned()));
    }
    extract(captured, TaskSource::Root, context_window)
        .to_json()
        .map_err(CaptureError::Encode)
}

/// Where a background was cut from its source — the boundary marker the
/// design names, so a later query can tell inherited context from work the
/// source did after the cut. A timestamp pair, not a position: compaction
/// rewrites positions, timestamps survive.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceBoundary {
    /// The lineage the background was cut from (the seed's source).
    pub source: TaskSource,
    /// The capture wall clock (UTC epoch milliseconds).
    pub captured_at: i64,
    /// How many messages the source's effective History held when
    /// captured — before pairing, trimming, and notes.
    pub source_messages: usize,
    /// The newest captured message's timestamp, when the source held any.
    pub last_message_at: Option<i64>,
}

/// The immutable starting background: the paired, filtered, trimmed
/// context a task's executor inherits, plus the boundary it was cut at and
/// the user-facing notices for the shapes that must not pass silently
/// (empty source, compacted source, truncated cut). Stored as
/// `tasks/<taskId>/background.json`; the driver composes it into the
/// executor's input as source-marked background material, separate from
/// the task's own instruction.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskBackground {
    pub boundary: SourceBoundary,
    pub messages: Vec<AgentMessage>,
    pub notices: Vec<String>,
}

impl TaskBackground {
    /// Whether nothing usable was inherited — the flag behind "an empty
    /// source never silently starts": the caller surfaces it to the user
    /// instead of creating a blank task.
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// Encode for the store's `background` argument.
    pub fn to_json(&self) -> Result<Vec<u8>, String> {
        serde_json::to_vec_pretty(self).map_err(|error| error.to_string())
    }

    /// Decode a stored background document — the read side the run driver
    /// composes the executor's first input from.
    pub fn from_json(bytes: &[u8]) -> Result<Self, String> {
        serde_json::from_slice(bytes).map_err(|error| error.to_string())
    }
}

/// Extract the reusable context from a captured effective History. Pure:
/// the capture (taken under the source's persistence lock) is already
/// released, so this never touches a lock, the disk, or the source.
///
/// `context_window` is the executor model's window; 0 means unknown and
/// trims nothing (the executor's own compaction then owns the overflow,
/// exactly as it would for a long conversation that started here).
pub fn extract(
    captured: Vec<AgentMessage>,
    source: TaskSource,
    context_window: u64,
) -> TaskBackground {
    let source_messages = captured.len();
    let last_message_at = captured.iter().map(message_timestamp).max();
    let paired = pair(captured);
    let (messages, dropped) = trim(paired, context_window);

    let mut notices = Vec::new();
    if source_messages == 0 {
        notices.push(
            "The source has no conversation history yet — there is nothing \
             to inherit, and this task must not start silently as a blank one."
                .into(),
        );
    }
    if dropped > 0 {
        notices.push(format!(
            "The inherited background was truncated to fit the executor's \
             context window; the earliest {dropped} message(s) were left out."
        ));
    }
    // The compaction summary is pinned by the trim, so its presence here
    // means the source was compacted and the inherited context begins at
    // its summary.
    if messages.first().is_some_and(is_compaction_summary_message) {
        notices.push(
            "The source conversation was compacted; the inherited background \
             begins at its compaction summary, and the details before it are \
             condensed."
                .into(),
        );
    }

    TaskBackground {
        boundary: SourceBoundary {
            source,
            captured_at: chrono::Utc::now().timestamp_millis(),
            source_messages,
            last_message_at,
        },
        messages,
        notices,
    }
}

/// Whether the message is a compaction summary — the leading custom message
/// a compacted History replays to.
fn is_compaction_summary_message(message: &AgentMessage) -> bool {
    matches!(
        message,
        AgentMessage::Custom(custom) if custom.role == "compactionSummary"
    )
}

fn message_timestamp(message: &AgentMessage) -> i64 {
    match message {
        AgentMessage::User(user) => user.timestamp,
        AgentMessage::Assistant(assistant) => assistant.timestamp,
        AgentMessage::ToolResult(result) => result.timestamp,
        AgentMessage::Custom(custom) => custom
            .value
            .get("timestamp")
            .and_then(|value| value.as_i64())
            .unwrap_or_default(),
    }
}

/// Rewrite a captured sequence so every tool call rides with its result and
/// nothing suspended does: complete pairs stay verbatim (including a call
/// whose source answered it with its own interrupted-result note), a call
/// the source never answered is dropped from its assistant message and
/// replaced by one short state note, and stray results drop.
///
/// The shape follows [`history::repair_history`]'s matching rules — a call
/// is answered by the next result for its id before the sequence moves on —
/// so the background agrees with what the source's own next request
/// carries. The pause test's real capture (a source held behind a pending
/// approval) pins this.
fn pair(captured: Vec<AgentMessage>) -> Vec<AgentMessage> {
    // Calls that will be answered: a result for the id arrives while the
    // call is still open.
    let mut open: Vec<String> = Vec::new();
    let mut answered: HashSet<String> = HashSet::new();
    for message in &captured {
        match message {
            AgentMessage::ToolResult(result) => {
                if let Some(position) = open.iter().position(|id| *id == result.tool_call_id) {
                    open.remove(position);
                    answered.insert(result.tool_call_id.clone());
                }
            }
            AgentMessage::Assistant(assistant) => {
                open = assistant
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        AssistantContent::ToolCall(call) => Some(call.id.clone()),
                        _ => None,
                    })
                    .collect();
            }
            _ => open.clear(),
        }
    }

    let mut out = Vec::with_capacity(captured.len());
    // Kept calls whose result has not been emitted yet — a result that does
    // not consume one of these is a stray and drops.
    let mut awaiting_result: HashSet<String> = HashSet::new();
    // Unanswered calls of the message being emitted; flushed as one note
    // once the message's kept results have landed, so the note never
    // splits a call from its result.
    let mut suspended: Vec<(String, String)> = Vec::new();
    for message in captured {
        match message {
            AgentMessage::Assistant(assistant) => {
                flush_suspended(&mut suspended, &mut out);
                // The repair invariant applies first: a message the run
                // ended on is rewritten to a normal end (or dropped when it
                // carries nothing), exactly as the source's own History
                // carries it.
                let Some(mut repaired) = history_assistant(&assistant) else {
                    continue;
                };
                let content = std::mem::take(&mut repaired.content);
                let mut kept = Vec::new();
                for block in content {
                    match block {
                        AssistantContent::ToolCall(call) if answered.contains(&call.id) => {
                            awaiting_result.insert(call.id.clone());
                            kept.push(AssistantContent::ToolCall(call));
                        }
                        AssistantContent::ToolCall(call) => {
                            suspended.push((call.id, call.name));
                        }
                        other => kept.push(other),
                    }
                }
                if !kept.is_empty() {
                    repaired.content = kept;
                    out.push(AgentMessage::Assistant(Box::new(repaired)));
                }
            }
            AgentMessage::ToolResult(result) => {
                if awaiting_result.remove(&result.tool_call_id) {
                    out.push(AgentMessage::ToolResult(result));
                }
            }
            other => {
                flush_suspended(&mut suspended, &mut out);
                out.push(other);
            }
        }
    }
    flush_suspended(&mut suspended, &mut out);
    out
}

/// Emit the state note for a message's suspended calls — after the
/// message's kept results, so the note never separates a pair.
fn flush_suspended(suspended: &mut Vec<(String, String)>, out: &mut Vec<AgentMessage>) {
    if suspended.is_empty() {
        return;
    }
    let names: Vec<String> = suspended.drain(..).map(|(_, name)| name).collect();
    let list = names
        .iter()
        .map(|name| format!("\"{name}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let (plural, verb, subject, pronoun) = if names.len() == 1 {
        ("call", "was", "it", "it")
    } else {
        ("calls", "were", "they", "them")
    };
    out.push(AgentMessage::User(UserMessage {
        role: RoleUser,
        content: UserContent::Text(format!(
            "The source conversation was cut off while its {list} tool \
             {plural} {verb} still open; {subject} may have partly run. \
             Nothing here re-runs {pronoun} — check the current state before \
             repeating any of it."
        )),
        timestamp: 0,
    }));
}

/// Trim the paired sequence to the executor's context window,
/// newest-first: a leading compaction summary stays pinned, the cut never
/// starts on a tool result (pairs survive whole), and the number of
/// dropped messages is returned for the truncation notice. A
/// `context_window` of 0 trims nothing.
fn trim(messages: Vec<AgentMessage>, context_window: u64) -> (Vec<AgentMessage>, usize) {
    if context_window == 0 {
        return (messages, 0);
    }
    let budget = context_window.saturating_sub(DEFAULT_COMPACTION_SETTINGS.reserve_tokens);
    // The pinned leading summary is kept whatever the cut drops; the body
    // behind it is what the cut walks.
    let pinned = messages.first().is_some_and(is_compaction_summary_message);
    let body = if pinned {
        &messages[1..]
    } else {
        &messages[..]
    };
    let mut start = 0;
    while start < body.len() && estimate_context_tokens(&body[start..]).tokens > budget {
        start += 1;
        // Never start the kept slice on a tool result: its call would be
        // gone. Skip to the next safe boundary.
        while start < body.len() && matches!(body[start], AgentMessage::ToolResult(_)) {
            start += 1;
        }
    }
    let mut kept = Vec::new();
    if pinned {
        kept.push(messages[0].clone());
    }
    kept.extend(body[start..].iter().cloned());
    (kept, start)
}

#[cfg(test)]
mod tests {
    use holt_core::ai::types::{
        AssistantMessage, BlockContent, RoleUser, StopReason, TextContent, ToolResultMessage,
        UserContent, UserMessage,
    };
    use serde_json::json;

    use super::*;

    const ROOT: &str = "chat-1";

    fn user(text: &str) -> AgentMessage {
        AgentMessage::User(UserMessage {
            role: RoleUser,
            content: UserContent::Text(text.into()),
            timestamp: 1,
        })
    }

    fn assistant(text: &str) -> AgentMessage {
        AgentMessage::Assistant(Box::new(AssistantMessage {
            content: vec![AssistantContent::Text(TextContent {
                text: text.into(),
                ..Default::default()
            })],
            model: "mock".into(),
            ..Default::default()
        }))
    }

    fn call_block(id: &str, name: &str) -> AssistantContent {
        AssistantContent::ToolCall(holt_core::ai::types::ToolCall {
            id: id.into(),
            name: name.into(),
            ..Default::default()
        })
    }

    fn result(id: &str) -> AgentMessage {
        AgentMessage::ToolResult(Box::new(ToolResultMessage {
            tool_call_id: id.into(),
            tool_name: "read".into(),
            content: vec![BlockContent::Text(TextContent {
                text: "ran".into(),
                ..Default::default()
            })],
            ..Default::default()
        }))
    }

    fn summary(text: &str) -> AgentMessage {
        AgentMessage::Custom(holt_core::agent::types::CustomAgentMessage::new(
            "compactionSummary",
            json!({"summary": text, "tokensBefore": 9000, "timestamp": 5}),
        ))
    }

    /// The usage that crosses the compaction threshold for the pinned test
    /// model (272k window − 16384 reserve), the same shape the compaction
    /// RPC suite pins.
    fn overflowing_usage() -> holt_core::ai::types::Usage {
        holt_core::ai::types::Usage {
            input: 260_000,
            output: 500,
            total_tokens: 260_500,
            ..crate::test_rpc::fixed_usage()
        }
    }

    fn call_ids(messages: &[AgentMessage]) -> Vec<String> {
        messages
            .iter()
            .flat_map(|message| match message {
                AgentMessage::Assistant(assistant) => assistant
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        AssistantContent::ToolCall(call) => Some(call.id.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>(),
                _ => Vec::new(),
            })
            .collect()
    }

    fn result_ids(messages: &[AgentMessage]) -> Vec<String> {
        messages
            .iter()
            .filter_map(|message| match message {
                AgentMessage::ToolResult(result) => Some(result.tool_call_id.clone()),
                _ => None,
            })
            .collect()
    }

    fn note_positions(messages: &[AgentMessage]) -> Vec<usize> {
        messages
            .iter()
            .enumerate()
            .filter_map(|(index, message)| match message {
                AgentMessage::User(user) => match &user.content {
                    UserContent::Text(text) if text.contains("cut off while") => Some(index),
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    fn note_texts(messages: &[AgentMessage]) -> Vec<String> {
        note_positions(messages)
            .into_iter()
            .map(|index| match &messages[index] {
                AgentMessage::User(user) => match &user.content {
                    UserContent::Text(text) => text.clone(),
                    _ => unreachable!(),
                },
                _ => unreachable!(),
            })
            .collect()
    }

    /// AC-01: a source paused between a tool call and its result — held
    /// behind a pending approval, the shape the gate itself produces —
    /// contributes its completed pair verbatim and its in-flight call as a
    /// state note only: no dangling call, nothing suspended to replay, and
    /// none of the approval's material. Once the source finishes the call,
    /// a fresh capture carries the completed pair and no note.
    #[tokio::test]
    async fn orchestration_snapshot_pausing_between_a_call_and_its_result_keeps_completed_results_and_copies_no_dangling_calls()
     {
        use crate::test_rpc::{Fixture, ScriptedProvider, ScriptedReply};

        let fixture = Fixture::new();
        std::fs::write(fixture.project_dir.path().join("gate.txt"), "before\n").unwrap();
        let provider = ScriptedProvider::new(vec![
            ScriptedReply::tool_call("call-1", "read", json!({ "path": "gate.txt" })),
            ScriptedReply::tool_call(
                "call-2",
                "write",
                json!({ "path": "gate.txt", "content": "after\n" }),
            ),
            ScriptedReply::text("done"),
        ]);
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        let (_, mut sessions) = crate::test_rpc::subscribe(&engine, ROOT).await;
        crate::test_rpc::run_prompt(&engine, ROOT, &fixture.cwd(), "edit gate.txt").await;

        // The gate pauses the Turn between call-2 and its result.
        let approval = crate::test_rpc::wait_for_gate(&engine, ROOT, "call-2", "pending").await;

        let chat = engine.service.runtime.loaded_chat(ROOT).unwrap();
        let captured = super::capture_chat(&chat).unwrap();
        let background = super::extract(captured, TaskSource::Root, 272_000);

        // The completed read pair rode verbatim.
        assert_eq!(result_ids(&background.messages), ["call-1"]);
        assert_eq!(
            call_ids(&background.messages),
            ["call-1"],
            "a dangling or missing call leaked: {background:?}"
        );
        let rendered = String::from_utf8_lossy(&background.to_json().unwrap()).into_owned();
        assert!(rendered.contains("before"), "{rendered}");

        // The in-flight write is described, never copied: no dangling call,
        // no suspended approval, no intent journal.
        let notes = note_texts(&background.messages);
        assert_eq!(notes.len(), 1, "{background:?}");
        assert!(notes[0].contains("\"write\""), "{notes:?}");
        assert!(notes[0].contains("may have partly run"), "{notes:?}");
        assert!(
            !rendered.contains(approval.as_str()),
            "the approval leaked: {rendered}"
        );
        assert!(!rendered.contains("toolIntent"), "{rendered}");
        // Nothing to warn about yet: the source has content and was not
        // compacted or truncated.
        assert!(background.notices.is_empty(), "{background:?}");

        // The call completes; a fresh capture carries the pair, with no
        // note left behind.
        crate::test_rpc::resolve_approval(&engine, &approval, json!({ "kind": "allow" })).await;
        crate::test_rpc::wait_for_session_status(&mut sessions, ROOT, "idle").await;
        let captured = super::capture_chat(&chat).unwrap();
        let settled = super::extract(captured, TaskSource::Root, 272_000);
        assert!(call_ids(&settled.messages).contains(&"call-2".to_string()));
        assert_eq!(call_ids(&settled.messages), result_ids(&settled.messages));
        assert!(note_texts(&settled.messages).is_empty(), "{settled:?}");
    }

    /// AC-02 (compaction half): a compacted source's background begins at
    /// its summary and still carries the constraints — the summary leads,
    /// a recent constraint in the retained tail rides verbatim, and the
    /// compaction is told to the user, never silent.
    #[tokio::test]
    async fn orchestration_snapshot_a_compacted_source_still_names_its_constraints() {
        use crate::test_rpc::{Fixture, ScriptedProvider, ScriptedReply};

        fn big_text(tokens: usize) -> String {
            let chars = tokens * 4;
            let mut text = String::with_capacity(chars);
            while text.len() < chars {
                text.push_str("compactable conversation content keeps going ");
            }
            text
        }

        let fixture = Fixture::new();
        let provider = ScriptedProvider::new(vec![
            ScriptedReply::text_with_usage(big_text(30_000), overflowing_usage()),
            // The summary request's reply; its own usage reports small, so
            // nothing further compacts.
            ScriptedReply::text("checkpoint summary text"),
            ScriptedReply::text("the reply after compaction"),
        ]);
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        let (_, mut sessions) = crate::test_rpc::subscribe(&engine, ROOT).await;
        crate::test_rpc::run_prompt(&engine, ROOT, &fixture.cwd(), "first prompt").await;
        crate::test_rpc::wait_for_session_status(&mut sessions, ROOT, "idle").await;
        // Past the window now: this Turn compacts first, then runs. The
        // constraint rides in the prompt the retained tail keeps verbatim.
        crate::test_rpc::run_prompt(
            &engine,
            ROOT,
            &fixture.cwd(),
            "the constraint is: config keys are lowercase",
        )
        .await;
        crate::test_rpc::wait_for_session_status(&mut sessions, ROOT, "idle").await;

        let chat = engine.service.runtime.loaded_chat(ROOT).unwrap();
        let captured = super::capture_chat(&chat).unwrap();
        let background = super::extract(captured, TaskSource::Root, 272_000);

        assert!(
            matches!(&background.messages[0], AgentMessage::Custom(custom) if custom.role == "compactionSummary"),
            "the summary must lead: {background:?}"
        );
        let rendered = serde_json::to_string(&background.messages).unwrap();
        assert!(
            rendered.contains("checkpoint summary text"),
            "the summary did not ride along: {rendered}"
        );
        assert!(
            rendered.contains("config keys are lowercase"),
            "the retained tail's constraint was lost: {rendered}"
        );
        assert!(
            background
                .notices
                .iter()
                .any(|notice| notice.contains("compacted")),
            "{background:?}"
        );
    }

    /// AC-02 (immutability half): the background taken from a source is
    /// frozen at its cut — later source turns append to the source and
    /// change a fresh capture, but the stored document the task was created
    /// with stays byte-for-byte identical.
    #[tokio::test]
    async fn orchestration_snapshot_later_source_appends_leave_a_taken_snapshot_unchanged() {
        use crate::test_rpc::{Fixture, ScriptedProvider, ScriptedReply};
        use holt_proto::{TaskAccess, TaskCreator, TaskSeed};

        let fixture = Fixture::new();
        let provider = ScriptedProvider::new(vec![
            ScriptedReply::text("first reply"),
            ScriptedReply::text("second reply"),
            ScriptedReply::text("third reply"),
        ]);
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        let (_, mut sessions) = crate::test_rpc::subscribe(&engine, ROOT).await;
        crate::test_rpc::run_prompt(&engine, ROOT, &fixture.cwd(), "first prompt").await;
        crate::test_rpc::wait_for_session_status(&mut sessions, ROOT, "idle").await;

        let chat = engine.service.runtime.loaded_chat(ROOT).unwrap();
        let captured = super::capture_chat(&chat).unwrap();
        let background = super::extract(captured, TaskSource::Root, 0);
        let bytes = background.to_json().unwrap();

        // The snapshot becomes a task's immutable starting background.
        let collection = engine.service.runtime.task_collection(ROOT).unwrap();
        let task = collection
            .create_task(
                TaskSeed {
                    title: "Follow-up".into(),
                    source: TaskSource::Root,
                    source_revision: 0,
                    created_by: TaskCreator::User,
                    access: TaskAccess::Investigation,
                    managed: false,
                    objective: "keep asking".into(),
                    criteria: vec![],
                    depends_on: vec![],
                },
                &bytes,
            )
            .unwrap();

        // The source moves on.
        crate::test_rpc::run_prompt(&engine, ROOT, &fixture.cwd(), "second prompt").await;
        crate::test_rpc::wait_for_session_status(&mut sessions, ROOT, "idle").await;

        // The stored document is byte-for-byte the cut that was taken.
        assert_eq!(
            collection.task_background(task.task_id.as_str()).unwrap(),
            Some(bytes.clone())
        );
        // A fresh capture sees the append; the old snapshot does not.
        let fresh = super::extract(super::capture_chat(&chat).unwrap(), TaskSource::Root, 0);
        let fresh_rendered = serde_json::to_string(&fresh.messages).unwrap();
        assert!(fresh_rendered.contains("second prompt"), "{fresh_rendered}");
        let taken = String::from_utf8_lossy(&bytes);
        assert!(!taken.contains("second prompt"), "{taken}");
        assert_ne!(fresh.to_json().unwrap(), bytes);
    }

    /// AC-02 (empty half): an empty source is flagged in the notices, and
    /// the legacy path refuses outright — a continuation must not start
    /// silently as a blank task wearing the record's identity. Hostile ids
    /// never build a path.
    #[test]
    fn orchestration_snapshot_an_empty_source_is_flagged_and_a_legacy_continuation_refuses_to_start_blank()
     {
        let background = super::extract(Vec::new(), TaskSource::Root, 272_000);
        assert!(background.is_empty());
        assert_eq!(background.boundary.source_messages, 0);
        assert_eq!(background.boundary.last_message_at, None);
        assert!(
            background
                .notices
                .iter()
                .any(|notice| notice.contains("no conversation history")),
            "{background:?}"
        );

        let dir = tempfile::tempdir().unwrap();
        let engine = crate::LocalEngine::assemble(&crate::EngineConfig {
            data_dir: dir.path().to_path_buf(),
            personal_skills_dir: None,
            stream_fn: None,
            search_backend_resolver: None,
            clock: None,
            exec_shell: None,
        })
        .unwrap();
        let runtime = engine.service.runtime.clone();
        let doc = format!("{ROOT}--sub--{}", uuid::Uuid::new_v4());
        // The child record replays nothing (no completed conversation) —
        // the legacy path refuses instead of handing back blank bytes.
        assert!(
            super::capture_legacy_child(dir.path(), ROOT, &doc)
                .unwrap()
                .is_empty()
        );
        let error = super::legacy_background(&runtime, ROOT, &doc, 272_000).unwrap_err();
        assert!(matches!(error, super::CaptureError::EmptySource), "{error}");

        let error = super::capture_legacy_child(dir.path(), "../escape", &doc).unwrap_err();
        assert!(
            matches!(
                error,
                super::CaptureError::PathUnsafe {
                    kind: "root chat id",
                    ..
                }
            ),
            "{error}"
        );
        let error = super::capture_legacy_child(dir.path(), ROOT, "not-a-child-id").unwrap_err();
        assert!(
            matches!(
                error,
                super::CaptureError::PathUnsafe {
                    kind: "legacy document id",
                    ..
                }
            ),
            "{error}"
        );
    }

    /// The window trim: a pinned leading summary, the newest conclusions
    /// kept, whole pairs never split, the cut recorded — and with an
    /// unknown window (0) nothing is cut at all.
    #[test]
    fn orchestration_snapshot_trims_to_the_model_window_keeps_the_summary_and_recent_conclusions_and_records_truncation()
     {
        // ~1000 estimated tokens apiece (the estimator divides chars by 4).
        let wall = |text: &str| format!("{:<width$}", text, width = 4000);
        let mut captured = vec![
            summary("the constraints: lowercase keys, no rewrites"),
            user(&wall("early instruction")),
            AgentMessage::Assistant(Box::new(AssistantMessage {
                content: vec![
                    AssistantContent::Text(TextContent {
                        text: wall("early conclusion"),
                        ..Default::default()
                    }),
                    call_block("call-1", "read"),
                ],
                model: "mock".into(),
                ..Default::default()
            })),
            result("call-1"),
        ];
        for index in 0..6 {
            captured.push(user(&wall(&format!("instruction {index}"))));
            captured.push(assistant(&wall(&format!("conclusion {index}"))));
        }

        // Unknown window: nothing is cut, and the only notice is the
        // pinned summary's compaction note.
        let whole = super::extract(captured.clone(), TaskSource::Root, 0);
        assert_eq!(whole.messages, captured);
        assert!(
            !whole
                .notices
                .iter()
                .any(|notice| notice.contains("truncated")),
            "{whole:?}"
        );

        // A window that fits only the summary and the last few messages:
        // the summary stays pinned, the newest instruction and conclusion
        // survive, the earliest are cut and counted, and the tool pair is
        // either fully present or fully gone — never a result alone.
        let estimate = estimate_context_tokens(&captured).tokens;
        let window = estimate * 3 / 5 + DEFAULT_COMPACTION_SETTINGS.reserve_tokens;
        let trimmed = super::extract(captured.clone(), TaskSource::Root, window);
        assert!(
            trimmed
                .notices
                .iter()
                .any(|notice| notice.contains("truncated")),
            "{trimmed:?}"
        );
        assert!(trimmed.messages.len() < captured.len());
        assert!(
            matches!(&trimmed.messages[0], AgentMessage::Custom(custom) if custom.role == "compactionSummary"),
            "the pinned summary was cut: {trimmed:?}"
        );
        assert_eq!(trimmed.messages.last().unwrap(), captured.last().unwrap());
        assert_eq!(
            call_ids(&trimmed.messages),
            result_ids(&trimmed.messages),
            "a pair was split by the cut"
        );
        let budget = window - DEFAULT_COMPACTION_SETTINGS.reserve_tokens;
        assert!(
            estimate_context_tokens(&trimmed.messages).tokens <= budget,
            "the trim overshot its budget"
        );
    }

    /// The pairing rules over a hand-built captured sequence: complete
    /// pairs stay verbatim, a call answered by the source's own
    /// interrupted-result note stays a pair, an unanswered call drops with
    /// one note, a stray result drops, and an aborted terminal message is
    /// normalized like the source's own History carries it.
    #[test]
    fn orchestration_snapshot_pairing_keeps_pairs_describes_suspended_calls_and_drops_strays() {
        let interrupted_pair = AgentMessage::Assistant(Box::new(AssistantMessage {
            content: vec![call_block("call-ran", "bash")],
            model: "mock".into(),
            ..Default::default()
        }));
        let pending_call = AgentMessage::Assistant(Box::new(AssistantMessage {
            content: vec![call_block("call-pending", "edit")],
            stop_reason: StopReason::Aborted,
            error_message: Some("the failure".into()),
            model: "mock".into(),
            ..Default::default()
        }));
        let captured = vec![
            user("go"),
            interrupted_pair,
            // The source's own repair answered this call with its
            // interrupted note — a complete, honest pair.
            AgentMessage::ToolResult(Box::new(ToolResultMessage {
                tool_call_id: "call-ran".into(),
                tool_name: "bash".into(),
                content: vec![BlockContent::Text(TextContent {
                    text: "The Turn was interrupted by the user while the \
                           \"bash\" tool call was running; it may have partly \
                           run. Check the current state before repeating it."
                        .into(),
                    ..Default::default()
                })],
                is_error: true,
                ..Default::default()
            })),
            pending_call,
            // A stray result for a call that never existed drops.
            result("call-ghost"),
            user("later"),
            assistant("done"),
        ];

        let paired = super::pair(captured);
        // The interrupted pair rides whole; the pending call is gone; the
        // stray is gone; nothing carries an error shell.
        assert_eq!(result_ids(&paired), ["call-ran"]);
        assert_eq!(call_ids(&paired), ["call-ran"]);
        let notes = note_texts(&paired);
        assert_eq!(notes.len(), 1, "{paired:?}");
        assert!(notes[0].contains("\"edit\""), "{notes:?}");
        // The note sits after the interrupted pair's result and before the
        // next user message — never inside a pair.
        let positions = note_positions(&paired);
        assert_eq!(positions.len(), 1);
        let note_index = positions[0];
        assert!(
            matches!(&paired[note_index - 1], AgentMessage::ToolResult(r) if r.tool_call_id == "call-ran"),
            "{paired:?}"
        );
        assert_eq!(paired[note_index + 1], user("later"));
        assert!(!paired.iter().any(
            |message| matches!(message, AgentMessage::Assistant(a) if a.error_message.is_some())
        ));
    }
}
