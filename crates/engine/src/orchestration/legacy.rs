//! Continue-eligibility of an already-finished ordinary child call
//! (dynamic-orchestration tech design §3.1, §3.3): the first continuation
//! of a finished subagent becomes a task whose source is
//! [`TaskSource::LegacyChild`] — the original document is the read-only
//! prefix, the continued turns append to the new task's own record, and
//! the original entry point returns to the same task.
//!
//! Eligibility is proven from the owning main chat's own call records,
//! never from caller-supplied fields — a submitted role mints nothing. A
//! `(rootChatId, legacyDocId)` pair qualifies only when the parent
//! transcript holds the spawn chip naming the document; the chip resolves
//! to an ordinary `Agent` tool call (a fan-out item through its container
//! call); the chip's badge names a plain `explorer` or `worker` role; the
//! chip carries a settled status; and the delegator's structured contract
//! is ruled out. Running, scripted (anything under a `Workflow:` chip —
//! and by the same genus gate any internal review or other non-`Agent`
//! record), structured, cross-chat, and unprovable documents stay
//! read-only: this module only ever reads those records — original return
//! values, parent tool state, script logs, and booked usage are never
//! rewritten.
//!
//! One task per `(rootChatId, legacyDocId)`: the store enforces the unique
//! index at commit and at load ([`StoreError::LegacySourceTaken`]), and
//! [`continue_child`] returns the existing task on a repeat query instead
//! of minting another.

use holt_core::agent::types::AgentMessage;
use holt_core::ai::types::AssistantContent;
use holt_doc::{MessagePart, SessionMessageEntry, SubagentStatus};
use holt_proto::{ChatTask, TaskAccess, TaskCreator, TaskSeed, TaskSource, ToolCall};

use crate::agent::AgentRuntime;
use crate::orchestration::store::StoreError;
use crate::subagents;

/// The verified lineage of a finished ordinary child call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LegacyChild {
    /// The child document id (`{rootChatId}--sub--{uuid}`).
    pub(crate) doc_id: String,
    /// The owning main chat the provenance was read from.
    pub(crate) parent_chat_id: String,
    /// The role proven from the original call's chip (`explorer` or
    /// `worker`).
    pub(crate) role: String,
    /// The role's continuation ceiling.
    pub(crate) access: TaskAccess,
    /// The settled status on the spawn chip (`done` or `failed`).
    pub(crate) status: SubagentStatus,
    /// The original call's chip id in the parent transcript — for a
    /// fan-out item, its container call's id.
    pub(crate) tool_id: String,
}

/// Why a legacy document cannot continue. The categories the PRD names
/// (REQ-01, §8): running, scripted, structured, cross-chat, and records
/// whose ordinary explorer/worker provenance cannot be proven.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum LegacyRefusal {
    /// No child record exists for the document under the named root
    /// (never ran here, deleted with its chat, or a malformed id).
    #[error("no child record exists for this document under this chat")]
    NotFound,
    /// The document belongs to another chat than the one asked about.
    #[error("document {doc_id} belongs to chat {parent}, not this chat")]
    CrossRoot { doc_id: String, parent: String },
    /// The child is running, or its chip does not yet prove a settled end.
    #[error("the child has not settled; nothing finished to continue from")]
    Running,
    /// The child was spawned inside a workflow script, not by an ordinary
    /// `Agent` call.
    #[error("the child was spawned by a workflow script, not an ordinary Agent call")]
    Script,
    /// The delegator required a structured result; the JSON contract is
    /// not a conversation to continue.
    #[error("the delegator required a structured result, not a conversation")]
    Structured,
    /// The records do not prove a finished ordinary explorer/worker call.
    #[error("the records do not prove a finished ordinary explorer or worker call: {reason}")]
    Unverifiable { reason: String },
}

/// The caller-supplied surface of a first continuation. Deliberately
/// narrow: the task's identity fields — source, access ceiling, creator,
/// management — are derived from the verified records, never taken from
/// the caller, so a submitted role cannot mint eligibility.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LegacySeed {
    pub(crate) title: String,
    pub(crate) objective: String,
    pub(crate) criteria: Vec<String>,
    /// The immutable read-only prefix bytes (the legacy snapshot slice
    /// owns their extraction); empty until that lands.
    pub(crate) background: Vec<u8>,
}

/// A legacy continuation's outcome: the task, and whether this call
/// created it — a repeat query finds the indexed task and changes nothing.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Continuation {
    pub(crate) task: ChatTask,
    pub(crate) created: bool,
}

/// Why a continuation could not be made.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ContinueError {
    /// The root chat has no task collection (not a registered chat, or
    /// its collection is kept-and-blocked).
    #[error("chat {0} has no usable task collection")]
    Root(String),
    /// The legacy record is not continuable.
    #[error("{0}")]
    Refused(#[from] LegacyRefusal),
    /// Storage refused or failed; the collection's committed state stands.
    #[error("{0}")]
    Store(#[from] StoreError),
}

/// Whether the role a call named carries a continuation ceiling — and
/// which. An explorer's read-only investigation keeps its read-only
/// ceiling; a worker's may mount development tools (still through the
/// permission gate).
fn access_for(role: &str) -> Option<TaskAccess> {
    match role {
        "explorer" => Some(TaskAccess::Investigation),
        "worker" => Some(TaskAccess::Development),
        _ => None,
    }
}

/// The parent transcript, freshest view first: a loaded chat runtime's
/// in-memory transcript — a child that finished mid-Turn is settled there
/// while its persisted entry may still read `running` — otherwise the
/// persisted log. Both are the same call records; the runtime just sees
/// them first. A transcript that cannot be read proves nothing, like any
/// unprovable record.
fn parent_entries(runtime: &AgentRuntime, root_chat_id: &str) -> Vec<SessionMessageEntry> {
    if let Some(chat) = runtime.loaded_chat(root_chat_id) {
        return chat
            .transcript
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
    }
    crate::store::load_transcript(&runtime.data_dir, root_chat_id).unwrap_or_default()
}

/// What the records decide about the delegator's structured contract: the
/// `output_schema` argument of the original call survives only in the
/// parent chat's History (the run journal — the transcript chip keeps a
/// badge subset, `subagent_type` among them, and a compaction discards
/// pre-compaction calls).
enum StructuredVerdict {
    /// The records prove no structured contract.
    Ordinary,
    /// The records prove the structured contract.
    Structured,
    /// The records cannot rule the contract out either way.
    Unknown,
}

fn structured_verdict(
    runtime: &AgentRuntime,
    root_chat_id: &str,
    tool_id: &str,
    doc_id: &str,
    status: SubagentStatus,
) -> StructuredVerdict {
    let child_dir = subagents::directory(&runtime.data_dir, root_chat_id);
    // A finished result file names its own contract: `run_child` writes
    // `.json` only for a structured child that delivered its result and
    // `.txt` for everything else — so a done child's `.txt` result is the
    // durable proof it never had a JSON contract, and its `.json` result
    // the durable proof it did. (A failed child always writes `.txt`, so
    // its file proves nothing either way.)
    if status == SubagentStatus::Done {
        let result = |extension: &str| {
            child_dir
                .join("results")
                .join(format!("{doc_id}.{extension}"))
        };
        if result("json").exists() {
            return StructuredVerdict::Structured;
        }
        if result("txt").exists() {
            return StructuredVerdict::Ordinary;
        }
    }
    // While the parent History still replays the original call, its own
    // arguments decide.
    if let Some(path) = crate::history::history_path(&runtime.data_dir, root_chat_id)
        && let Ok(replayed) = crate::history::replay_at(&path)
    {
        for message in &replayed.messages {
            let AgentMessage::Assistant(message) = message else {
                continue;
            };
            for content in &message.content {
                if let AssistantContent::ToolCall(call) = content
                    && call.name == "Agent"
                    && call.id == tool_id
                {
                    return if call.arguments.contains_key("output_schema") {
                        StructuredVerdict::Structured
                    } else {
                        StructuredVerdict::Ordinary
                    };
                }
            }
        }
    }
    // Compacted away: the child's own `submit_result` chip still proves a
    // structured contract positively.
    if let Ok(entries) = crate::store::load_transcript(&child_dir, doc_id)
        && entries.iter().flat_map(|entry| &entry.parts).any(|part| {
            matches!(
                part,
                MessagePart::Tool {
                    call: ToolCall::Unknown { name, .. },
                    ..
                } if name == "submit_result"
            )
        })
    {
        return StructuredVerdict::Structured;
    }
    StructuredVerdict::Unknown
}

/// Verify that a finished child record may continue into a task, reading
/// the provenance off the owning chat's own call records. Only a settled
/// ordinary `Agent` call — plain explorer or worker, no structured result
/// — passes; everything else gets the matching [`LegacyRefusal`].
pub(crate) fn verify(
    runtime: &AgentRuntime,
    root_chat_id: &str,
    doc_id: &str,
) -> Result<LegacyChild, LegacyRefusal> {
    // Ownership first: the doc id names its parent chat and an
    // engine-minted UUID — anything else was never a child record here.
    let Some(parent) = subagents::parent_id(doc_id) else {
        return Err(LegacyRefusal::NotFound);
    };
    if parent != root_chat_id {
        return Err(LegacyRefusal::CrossRoot {
            doc_id: doc_id.to_owned(),
            parent: parent.to_owned(),
        });
    }
    let child_dir = subagents::directory(&runtime.data_dir, root_chat_id);
    if !crate::store::transcript_exists(&child_dir, doc_id) {
        return Err(LegacyRefusal::NotFound);
    }
    // Live in this process: refuse before any record reading can be
    // outrun by a settle that has not landed yet.
    if runtime.subagents.is_running(doc_id) {
        return Err(LegacyRefusal::Running);
    }
    let entries = parent_entries(runtime, root_chat_id);
    let parts = || entries.iter().flat_map(|entry| entry.parts.iter());
    let Some((chip_id, chip_call, status)) = parts().find_map(|part| match part {
        MessagePart::Tool {
            id,
            call,
            subagent_ref: Some(doc_ref),
            subagent_status,
            ..
        } if doc_ref == doc_id => Some((id.as_str(), call, *subagent_status)),
        _ => None,
    }) else {
        return Err(LegacyRefusal::Unverifiable {
            reason: "no spawn chip in the parent transcript names this document".into(),
        });
    };
    // The chip is the child's record; the ORIGINAL call is the chip itself
    // for a single spawn, or the container call for a fan-out item.
    let (tool_id, original_call) = match chip_id.split_once("#item-") {
        Some((container_id, _)) => {
            let container = parts().find_map(|part| match part {
                MessagePart::Tool { id, call, .. } if id == container_id => Some(call),
                _ => None,
            });
            match container {
                Some(call) => (container_id, call),
                None => {
                    return Err(LegacyRefusal::Unverifiable {
                        reason: "the spawn chip is a fan-out item, but its container call is gone"
                            .into(),
                    });
                }
            }
        }
        None => (chip_id, chip_call),
    };
    // Genus: an ordinary `Agent` tool call is the only shape that proves
    // an explorer/worker delegation. A script child resolves to its
    // `Workflow:` container; any other genus — including an internal
    // review record — cannot prove the role, and a synthetic display name
    // standing where the call should be proves nothing.
    let ToolCall::Unknown { name, input } = original_call else {
        return Err(LegacyRefusal::Unverifiable {
            reason: "the original call does not decode as a plain Agent tool call".into(),
        });
    };
    if name.starts_with("Workflow:") {
        return Err(LegacyRefusal::Script);
    }
    if name != "Agent" {
        return Err(LegacyRefusal::Unverifiable {
            reason: format!("the chip resolves to {name:?}, not an ordinary Agent call"),
        });
    }
    // The role rides the chip's badge — the input subset the transcript
    // sanitization keeps on a spawn (`subagent_type`), so it is durable
    // where the full arguments are not.
    let Some(role) = input
        .as_ref()
        .and_then(|args| args["subagent_type"].as_str())
    else {
        return Err(LegacyRefusal::Unverifiable {
            reason: "the call record names no subagent role".into(),
        });
    };
    let Some(access) = access_for(role) else {
        return Err(LegacyRefusal::Unverifiable {
            reason: format!("the call names {role:?}, which is not a plain explorer or worker"),
        });
    };
    // The chip's settled status is the final state. A running chip — even
    // with no live child, where the restart will settle it as aborted —
    // does not prove a finished result.
    let Some(settled @ (SubagentStatus::Done | SubagentStatus::Failed)) = status else {
        return Err(match status {
            Some(SubagentStatus::Running) => LegacyRefusal::Running,
            Some(SubagentStatus::Cancelled) => LegacyRefusal::Unverifiable {
                reason: "the chip records a child withdrawn by a stop, not a finished result"
                    .into(),
            },
            _ => LegacyRefusal::Unverifiable {
                reason: "the spawn chip carries no settled status".into(),
            },
        });
    };
    // Last, rule out the delegator's structured contract.
    match structured_verdict(runtime, root_chat_id, tool_id, doc_id, settled) {
        StructuredVerdict::Structured => return Err(LegacyRefusal::Structured),
        StructuredVerdict::Unknown => {
            return Err(LegacyRefusal::Unverifiable {
                reason: "the call's arguments are no longer in the chat History and the child \
                         shows no submit_result call; a structured result contract cannot be \
                         ruled out"
                    .into(),
            });
        }
        StructuredVerdict::Ordinary => {}
    }
    Ok(LegacyChild {
        doc_id: doc_id.to_owned(),
        parent_chat_id: root_chat_id.to_owned(),
        role: role.to_owned(),
        access,
        status: settled,
        tool_id: tool_id.to_owned(),
    })
}

/// Find or create the one task a finished ordinary child continues into.
/// A repeat query returns the indexed task unchanged — verification gates
/// creation only, so a task that exists stands even if its records were
/// pruned since. A fresh continuation must pass [`verify`], and the task
/// is minted with the identity the records prove: source
/// [`TaskSource::LegacyChild`], the verified role's access ceiling,
/// user-created, unmanaged.
pub(crate) fn continue_child(
    runtime: &AgentRuntime,
    root_chat_id: &str,
    doc_id: &str,
    seed: LegacySeed,
) -> Result<Continuation, ContinueError> {
    let collection = match runtime.task_collection(root_chat_id) {
        Ok(collection) => collection,
        Err(error) => return Err(ContinueError::Root(error.to_string())),
    };
    // The `(rootChatId, legacyDocId)` index: an existing continuation is
    // the answer, whatever the records look like now.
    if let Some(task) = indexed_task(&collection, doc_id) {
        return Ok(Continuation {
            task,
            created: false,
        });
    }
    let verified = verify(runtime, root_chat_id, doc_id).map_err(ContinueError::Refused)?;
    let created = collection.create_task(
        TaskSeed {
            title: seed.title,
            source: TaskSource::LegacyChild {
                doc_id: doc_id.to_owned(),
            },
            // The legacy document itself is the frozen boundary; no
            // source-side revision applies.
            source_revision: 0,
            created_by: TaskCreator::User,
            access: verified.access,
            managed: false,
            objective: seed.objective,
            criteria: seed.criteria,
            depends_on: Vec::new(),
        },
        &seed.background,
    );
    match created {
        Ok(task) => Ok(Continuation {
            task,
            created: true,
        }),
        // The index pre-check and the commit are two critical sections: a
        // concurrent first continuation can win the index between them,
        // and the store refuses this one's double-create. The winner's
        // task is the answer — exactly what a repeat query returns.
        Err(error @ StoreError::LegacySourceTaken { .. }) => {
            match indexed_task(&collection, doc_id) {
                Some(task) => Ok(Continuation {
                    task,
                    created: false,
                }),
                // Unreachable while the store's commit-time check and the
                // frame hold together; the refusal stands rather than lie.
                None => Err(ContinueError::Store(error)),
            }
        }
        Err(error) => Err(ContinueError::Store(error)),
    }
}

/// The task a legacy document already continues into, per the
/// `(rootChatId, legacyDocId)` index — `None` while no continuation
/// exists. The eligibility listing reads it to bind an entry to its task
/// even when the record pruned the documents verification would read.
pub(crate) fn indexed_task(
    collection: &crate::orchestration::store::TaskCollection,
    doc_id: &str,
) -> Option<ChatTask> {
    collection
        .snapshot()
        .tasks
        .into_iter()
        .find(|task| matches!(&task.source, TaskSource::LegacyChild { doc_id: existing } if existing == doc_id))
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use holt_core::ai::types::{AssistantMessage, ToolCall as CoreToolCall, ToolCallArguments};
    use holt_doc::{MessagePart, MessageRole, MessageStatus, SessionMessageEntry};
    use holt_proto::{Chat, ChatConfig, PermissionMode, ProviderId};
    use serde_json::{Value, json};

    use crate::LocalEngine;

    use super::*;

    const ROOT: &str = "chat-1";

    fn engine(dir: &Path) -> LocalEngine {
        crate::LocalEngine::assemble(&crate::EngineConfig {
            data_dir: dir.to_path_buf(),
            personal_skills_dir: None,
            stream_fn: None,
            search_backend_resolver: None,
            clock: None,
            exec_shell: None,
        })
        .unwrap()
    }

    fn chat_row(id: &str) -> Chat {
        Chat {
            id: id.into(),
            device_id: "d".into(),
            cwd: Some("/tmp".into()),
            config: Some(ChatConfig {
                provider: ProviderId("test".into()),
                model: "model".into(),
                reasoning: None,
                model_options: serde_json::Map::new(),
                permission_mode: PermissionMode::default(),
                scope: holt_proto::ChatScope::Normal,
            }),
            created_at: chrono::Utc::now(),
            title: None,
            title_source: holt_proto::TitleSource::Automatic,
            title_task_started: false,
            archived: false,
            pinned: false,
            branch: None,
            checkout_id: None,
            source_context: None,
            last_message_preview: None,
            last_message_at: None,
            space_id: None,
            last_seen_at: None,
            room_gen: None,
            compact_before_next_turn: false,
            plan_mode: None,
            provider_mode: false,
            worktree: None,
            routine_run: None,
            goal: None,
        }
    }

    fn register_root(engine: &LocalEngine, id: &str) {
        engine
            .service
            .runtime
            .chats
            .write()
            .unwrap()
            .push(chat_row(id));
    }

    fn doc(root: &str, suffix: &str) -> String {
        format!("{root}--sub--11111111-1111-1111-1111-1111111111{suffix}")
    }

    /// The spawn chip's input as the transcript sanitization persists it:
    /// the badge subset keeps `subagent_type` (the role) and drops the
    /// rest — the prompt above all.
    fn badge(role: &str) -> Value {
        json!({"subagent_type": role})
    }

    fn call(name: &str, input: Option<Value>) -> ToolCall {
        ToolCall::Unknown {
            name: name.to_owned(),
            input,
        }
    }

    fn chip(
        id: &str,
        call: ToolCall,
        doc_id: Option<&str>,
        status: Option<SubagentStatus>,
    ) -> MessagePart {
        MessagePart::Tool {
            id: id.to_owned(),
            call,
            is_error: false,
            resolved: status.is_some(),
            output: None,
            diff: None,
            output_ref: None,
            output_bytes: None,
            diff_ref: None,
            diff_stats: None,
            subagent_ref: doc_id.map(str::to_owned),
            subagent_status: status,
            subagent_tail: None,
            subagent_usage: None,
            gate: None,
        }
    }

    fn entry(parts: Vec<MessagePart>) -> SessionMessageEntry {
        SessionMessageEntry {
            id: format!("entry-{}", uuid::Uuid::new_v4()),
            role: MessageRole::Assistant,
            parts,
            created_at: 1,
            device_id: "d".into(),
            status: Some(MessageStatus::Complete),
            continuation_of: None,
        }
    }

    fn brief_entry() -> SessionMessageEntry {
        SessionMessageEntry {
            id: "brief".into(),
            role: MessageRole::User,
            parts: vec![MessagePart::Text {
                id: "brief".into(),
                text: "Investigate the module".into(),
            }],
            created_at: 1,
            device_id: "d".into(),
            status: Some(MessageStatus::Complete),
            continuation_of: None,
        }
    }

    /// A child's records: the child document exists (its brief), and the
    /// parent transcript carries the given call-record parts.
    fn spawn_child(dir: &Path, root: &str, child: &str, parts: Vec<MessagePart>) {
        let child_dir = subagents::directory(dir, root);
        crate::store::append_transcript_entry(&child_dir, child, &brief_entry()).unwrap();
        crate::store::append_transcript_entry(dir, root, &entry(parts)).unwrap();
    }

    /// A part of the child's own transcript — where its own work, a
    /// `submit_result` call included, is retained.
    fn child_work(dir: &Path, root: &str, child: &str, parts: Vec<MessagePart>) {
        let child_dir = subagents::directory(dir, root);
        crate::store::append_transcript_entry(&child_dir, child, &entry(parts)).unwrap();
    }

    /// The parent History's record of the original call — the full
    /// arguments, where `output_schema` is visible and the transcript
    /// badge is not.
    fn write_history_call(dir: &Path, root: &str, tool_id: &str, role: &str, structured: bool) {
        let mut arguments = ToolCallArguments::new();
        arguments.insert("subagent_type".into(), json!(role));
        if structured {
            arguments.insert("output_schema".into(), json!({"type": "object"}));
        }
        let message = AgentMessage::Assistant(Box::new(AssistantMessage {
            content: vec![AssistantContent::ToolCall(CoreToolCall {
                id: tool_id.to_owned(),
                name: "Agent".into(),
                arguments,
                ..Default::default()
            })],
            ..Default::default()
        }));
        crate::history::append_message(dir, root, &message).unwrap();
    }

    /// A finished child's result file — `.txt` for an ordinary child or a
    /// failed one, `.json` for a structured child that delivered.
    fn write_result(dir: &Path, root: &str, child: &str, extension: &str) {
        let results = subagents::directory(dir, root).join("results");
        std::fs::create_dir_all(&results).unwrap();
        std::fs::write(results.join(format!("{child}.{extension}")), "result").unwrap();
    }

    /// AC-01 (ceilings): a finished explorer and worker both verify, each
    /// with its own access ceiling, read from the parent call record —
    /// a settled failure is still a finished ordinary call.
    #[test]
    fn orchestration_legacy_explorer_and_worker_verify_with_their_own_ceilings() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path());
        let explorer = doc(ROOT, "01");
        let worker = doc(ROOT, "02");
        spawn_child(
            dir.path(),
            ROOT,
            &explorer,
            vec![chip(
                "spawn-1",
                call("Agent", Some(badge("explorer"))),
                Some(&explorer),
                Some(SubagentStatus::Done),
            )],
        );
        write_history_call(dir.path(), ROOT, "spawn-1", "explorer", false);
        spawn_child(
            dir.path(),
            ROOT,
            &worker,
            vec![chip(
                "spawn-2",
                call("Agent", Some(badge("worker"))),
                Some(&worker),
                Some(SubagentStatus::Failed),
            )],
        );
        write_history_call(dir.path(), ROOT, "spawn-2", "worker", false);

        let explorer = verify(&engine.service.runtime, ROOT, &explorer).unwrap();
        assert_eq!(explorer.role, "explorer");
        assert_eq!(explorer.access, TaskAccess::Investigation);
        assert_eq!(explorer.status, SubagentStatus::Done);
        assert_eq!(explorer.tool_id, "spawn-1");
        assert_eq!(explorer.parent_chat_id, ROOT);

        let worker = verify(&engine.service.runtime, ROOT, &worker).unwrap();
        assert_eq!(worker.role, "worker");
        assert_eq!(worker.access, TaskAccess::Development);
        assert_eq!(worker.status, SubagentStatus::Failed);
    }

    /// AC-01 (fan-out half): a fan-out item verifies through its
    /// container's call record — the item chip alone carries no role — and
    /// the provenance anchor names the container call.
    #[test]
    fn orchestration_legacy_fanout_items_verify_through_their_container_call() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path());
        let first = doc(ROOT, "01");
        let second = doc(ROOT, "02");
        spawn_child(
            dir.path(),
            ROOT,
            &first,
            vec![
                // The container: the real Agent call, no doc of its own.
                chip(
                    "spawn-1",
                    call("Agent", Some(badge("explorer"))),
                    None,
                    None,
                ),
                chip(
                    "spawn-1#item-0",
                    call("Agent: Inspect auth", None),
                    Some(&first),
                    Some(SubagentStatus::Done),
                ),
                chip(
                    "spawn-1#item-1",
                    call("Agent: Inspect billing", None),
                    Some(&second),
                    Some(SubagentStatus::Done),
                ),
            ],
        );
        // `second` needs its own child record too.
        let child_dir = subagents::directory(dir.path(), ROOT);
        crate::store::append_transcript_entry(&child_dir, &second, &brief_entry()).unwrap();
        write_history_call(dir.path(), ROOT, "spawn-1", "explorer", false);

        let verified = verify(&engine.service.runtime, ROOT, &first).unwrap();
        assert_eq!(verified.access, TaskAccess::Investigation);
        assert_eq!(verified.tool_id, "spawn-1", "the container is the anchor");
        let verified = verify(&engine.service.runtime, ROOT, &second).unwrap();
        assert_eq!(verified.access, TaskAccess::Investigation);
        assert_eq!(verified.tool_id, "spawn-1");

        // A worker fan-out carries the development ceiling to each item.
        let third = doc(ROOT, "03");
        spawn_child(
            dir.path(),
            ROOT,
            &third,
            vec![
                chip("spawn-2", call("Agent", Some(badge("worker"))), None, None),
                chip(
                    "spawn-2#item-0",
                    call("Agent: Fix auth", None),
                    Some(&third),
                    Some(SubagentStatus::Done),
                ),
            ],
        );
        write_history_call(dir.path(), ROOT, "spawn-2", "worker", false);
        let verified = verify(&engine.service.runtime, ROOT, &third).unwrap();
        assert_eq!(verified.access, TaskAccess::Development);
    }

    /// AC-02 (running): a chip without a settled end is refused, and so is
    /// a child still live in the process even though its chip already
    /// reads done — the settle has not landed yet.
    #[test]
    fn orchestration_legacy_a_running_child_is_not_continuable() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path());
        let running = doc(ROOT, "01");
        spawn_child(
            dir.path(),
            ROOT,
            &running,
            vec![chip(
                "spawn-1",
                call("Agent", Some(badge("explorer"))),
                Some(&running),
                Some(SubagentStatus::Running),
            )],
        );
        let error = verify(&engine.service.runtime, ROOT, &running).unwrap_err();
        assert_eq!(error, LegacyRefusal::Running);

        // A chip that settled while the run_child settle has not: live in
        // the registry, refused before the records are read.
        let live = doc(ROOT, "02");
        spawn_child(
            dir.path(),
            ROOT,
            &live,
            vec![chip(
                "spawn-2",
                call("Agent", Some(badge("explorer"))),
                Some(&live),
                Some(SubagentStatus::Done),
            )],
        );
        let child_dir = subagents::directory(dir.path(), ROOT);
        engine
            .service
            .runtime
            .subagents
            .children
            .lock()
            .unwrap()
            .insert(
                live.clone(),
                Arc::new(crate::agent::ChatRuntime::load(&child_dir, &live, "d")),
            );
        let error = verify(&engine.service.runtime, ROOT, &live).unwrap_err();
        assert_eq!(error, LegacyRefusal::Running);
    }

    /// AC-02 (script): a workflow item resolves to its `Workflow:`
    /// container and is refused, no matter how ordinary its chip looks.
    #[test]
    fn orchestration_legacy_a_workflow_script_child_is_not_continuable() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path());
        let scripted = doc(ROOT, "01");
        spawn_child(
            dir.path(),
            ROOT,
            &scripted,
            vec![
                chip(
                    "wf-1",
                    call(
                        "Workflow: Audit release notes",
                        Some(json!({"plan": {"steps": []}})),
                    ),
                    None,
                    Some(SubagentStatus::Done),
                ),
                chip(
                    "wf-1#item-0",
                    call("Agent: Gather versions", Some(json!({"step": "gather"}))),
                    Some(&scripted),
                    Some(SubagentStatus::Done),
                ),
            ],
        );
        let error = verify(&engine.service.runtime, ROOT, &scripted).unwrap_err();
        assert_eq!(error, LegacyRefusal::Script);
    }

    /// AC-02 (structured): the delegator's JSON contract is not a
    /// conversation. The History's full arguments decide while they are
    /// still replayed — for a single call and for a whole fan-out through
    /// its container.
    #[test]
    fn orchestration_legacy_structured_children_are_not_continuable() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path());
        let single = doc(ROOT, "01");
        spawn_child(
            dir.path(),
            ROOT,
            &single,
            vec![chip(
                "spawn-1",
                call("Agent", Some(badge("explorer"))),
                Some(&single),
                Some(SubagentStatus::Done),
            )],
        );
        write_history_call(dir.path(), ROOT, "spawn-1", "explorer", true);
        let fanout = doc(ROOT, "02");
        spawn_child(
            dir.path(),
            ROOT,
            &fanout,
            vec![
                chip(
                    "spawn-2",
                    call("Agent", Some(badge("explorer"))),
                    None,
                    None,
                ),
                chip(
                    "spawn-2#item-0",
                    call("Agent: Inspect auth", None),
                    Some(&fanout),
                    Some(SubagentStatus::Done),
                ),
            ],
        );
        write_history_call(dir.path(), ROOT, "spawn-2", "explorer", true);
        for (name, id) in [("single", &single), ("fan-out item", &fanout)] {
            let error = verify(&engine.service.runtime, ROOT, id).unwrap_err();
            assert_eq!(error, LegacyRefusal::Structured, "{name}");
        }
    }

    /// AC-02 (structured, compacted chat): once the History no longer
    /// replays the call, the child's own records still decide — a `.json`
    /// result or a `submit_result` chip proves the contract, while a done
    /// child's `.txt` result proves it never had one. With neither, the
    /// contract cannot be ruled out and the record stays read-only.
    #[test]
    fn orchestration_legacy_a_compacted_chat_still_decides_the_structured_contract() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path());

        // Done + `.txt`: ordinary, provably.
        let plain = doc(ROOT, "01");
        spawn_child(
            dir.path(),
            ROOT,
            &plain,
            vec![chip(
                "spawn-1",
                call("Agent", Some(badge("explorer"))),
                Some(&plain),
                Some(SubagentStatus::Done),
            )],
        );
        write_result(dir.path(), ROOT, &plain, "txt");
        let verified = verify(&engine.service.runtime, ROOT, &plain).unwrap();
        assert_eq!(verified.access, TaskAccess::Investigation);

        // Done + `.json`: the structured delivery, provably.
        let delivered = doc(ROOT, "02");
        spawn_child(
            dir.path(),
            ROOT,
            &delivered,
            vec![chip(
                "spawn-2",
                call("Agent", Some(badge("explorer"))),
                Some(&delivered),
                Some(SubagentStatus::Done),
            )],
        );
        write_result(dir.path(), ROOT, &delivered, "json");
        let error = verify(&engine.service.runtime, ROOT, &delivered).unwrap_err();
        assert_eq!(error, LegacyRefusal::Structured);

        // The child's own `submit_result` chip: positive proof.
        let submitted = doc(ROOT, "03");
        spawn_child(
            dir.path(),
            ROOT,
            &submitted,
            vec![chip(
                "spawn-3",
                call("Agent", Some(badge("explorer"))),
                Some(&submitted),
                Some(SubagentStatus::Done),
            )],
        );
        child_work(
            dir.path(),
            ROOT,
            &submitted,
            vec![chip("submit-1", call("submit_result", None), None, None)],
        );
        let error = verify(&engine.service.runtime, ROOT, &submitted).unwrap_err();
        assert_eq!(error, LegacyRefusal::Structured);

        // No History, no result file, no submit chip: the contract cannot
        // be ruled out — read-only, whatever the chip looks like.
        let mysterious = doc(ROOT, "04");
        spawn_child(
            dir.path(),
            ROOT,
            &mysterious,
            vec![chip(
                "spawn-4",
                call("Agent", Some(badge("explorer"))),
                Some(&mysterious),
                Some(SubagentStatus::Done),
            )],
        );
        let error = verify(&engine.service.runtime, ROOT, &mysterious).unwrap_err();
        assert!(
            matches!(error, LegacyRefusal::Unverifiable { .. }),
            "{error}"
        );
    }

    /// AC-02 (cross-chat and unprovable): another chat's document is
    /// refused without reading its records; a malformed, missing, chipless,
    /// roleless, or containerless record cannot prove an ordinary call —
    /// the shape any internal review or foreign genus takes, and the shape
    /// a hand-forged record takes when the UI submits a role of its own.
    #[test]
    fn orchestration_legacy_cross_chat_and_unprovable_records_are_not_continuable() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path());
        register_root(&engine, ROOT);
        register_root(&engine, "chat-2");

        // Another chat's finished child, complete with its own records.
        let foreign = doc("chat-2", "01");
        spawn_child(
            dir.path(),
            "chat-2",
            &foreign,
            vec![chip(
                "spawn-1",
                call("Agent", Some(badge("explorer"))),
                Some(&foreign),
                Some(SubagentStatus::Done),
            )],
        );
        let error = verify(&engine.service.runtime, ROOT, &foreign).unwrap_err();
        assert_eq!(
            error,
            LegacyRefusal::CrossRoot {
                doc_id: foreign.clone(),
                parent: "chat-2".into(),
            }
        );

        // Malformed id: never an engine-minted child document.
        let error = verify(&engine.service.runtime, ROOT, "chat-1--sub--nope").unwrap_err();
        assert_eq!(error, LegacyRefusal::NotFound);
        // Well-formed id, no child record.
        let missing = doc(ROOT, "02");
        let error = verify(&engine.service.runtime, ROOT, &missing).unwrap_err();
        assert_eq!(error, LegacyRefusal::NotFound);

        // A child record with no spawn chip naming it: hand-forged.
        let forged = doc(ROOT, "03");
        let child_dir = subagents::directory(dir.path(), ROOT);
        crate::store::append_transcript_entry(&child_dir, &forged, &brief_entry()).unwrap();
        let error = verify(&engine.service.runtime, ROOT, &forged).unwrap_err();
        assert!(
            matches!(error, LegacyRefusal::Unverifiable { .. }),
            "{error}"
        );

        // The chip's call carries no role badge: not provably an ordinary
        // explorer/worker delegation.
        let roleless = doc(ROOT, "04");
        spawn_child(
            dir.path(),
            ROOT,
            &roleless,
            vec![chip(
                "spawn-4",
                call("Agent", None),
                Some(&roleless),
                Some(SubagentStatus::Done),
            )],
        );
        let error = verify(&engine.service.runtime, ROOT, &roleless).unwrap_err();
        assert!(
            matches!(error, LegacyRefusal::Unverifiable { .. }),
            "{error}"
        );

        // A fan-out item whose container call is gone: provenance cut.
        let orphaned = doc(ROOT, "05");
        spawn_child(
            dir.path(),
            ROOT,
            &orphaned,
            vec![chip(
                "spawn-5#item-0",
                call("Agent: Inspect auth", None),
                Some(&orphaned),
                Some(SubagentStatus::Done),
            )],
        );
        let error = verify(&engine.service.runtime, ROOT, &orphaned).unwrap_err();
        assert!(
            matches!(error, LegacyRefusal::Unverifiable { .. }),
            "{error}"
        );

        // A withdrawn chip is not a finished result.
        let withdrawn = doc(ROOT, "06");
        spawn_child(
            dir.path(),
            ROOT,
            &withdrawn,
            vec![chip(
                "spawn-6",
                call("Agent", Some(badge("explorer"))),
                Some(&withdrawn),
                Some(SubagentStatus::Cancelled),
            )],
        );
        let error = verify(&engine.service.runtime, ROOT, &withdrawn).unwrap_err();
        assert!(
            matches!(error, LegacyRefusal::Unverifiable { .. }),
            "{error}"
        );
    }

    /// AC-01 (continuation): the task is minted with the identity the
    /// records prove — legacy source, the role's ceiling, user-created,
    /// unmanaged — and a refused record creates nothing.
    #[test]
    fn orchestration_legacy_a_continuation_carries_the_verified_identity() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path());
        register_root(&engine, ROOT);
        let explorer = doc(ROOT, "01");
        spawn_child(
            dir.path(),
            ROOT,
            &explorer,
            vec![chip(
                "spawn-1",
                call("Agent", Some(badge("explorer"))),
                Some(&explorer),
                Some(SubagentStatus::Done),
            )],
        );
        write_history_call(dir.path(), ROOT, "spawn-1", "explorer", false);
        let worker = doc(ROOT, "02");
        spawn_child(
            dir.path(),
            ROOT,
            &worker,
            vec![chip(
                "spawn-2",
                call("Agent", Some(badge("worker"))),
                Some(&worker),
                Some(SubagentStatus::Done),
            )],
        );
        write_history_call(dir.path(), ROOT, "spawn-2", "worker", false);
        let scripted = doc(ROOT, "03");
        spawn_child(
            dir.path(),
            ROOT,
            &scripted,
            vec![
                chip(
                    "wf-1",
                    call("Workflow: Audit", Some(json!({"plan": {}}))),
                    None,
                    None,
                ),
                chip(
                    "wf-1#item-0",
                    call("Agent: Gather", Some(json!({"step": "gather"}))),
                    Some(&scripted),
                    Some(SubagentStatus::Done),
                ),
            ],
        );

        let seed = |title: &str| LegacySeed {
            title: title.into(),
            objective: "Follow up on the investigation".into(),
            criteria: vec!["The follow-up quotes the original findings".into()],
            background: b"the read-only prefix".to_vec(),
        };
        let first =
            continue_child(&engine.service.runtime, ROOT, &explorer, seed("Search box")).unwrap();
        assert!(first.created);
        assert_eq!(
            first.task.source,
            TaskSource::LegacyChild {
                doc_id: explorer.clone()
            }
        );
        assert_eq!(first.task.access, TaskAccess::Investigation);
        assert_eq!(first.task.created_by, TaskCreator::User);
        assert!(!first.task.managed);
        assert_eq!(first.task.root_chat_id, ROOT);
        assert_eq!(first.task.phase, holt_proto::TaskPhase::Idle);

        let second =
            continue_child(&engine.service.runtime, ROOT, &worker, seed("Pinyin")).unwrap();
        assert_eq!(second.task.access, TaskAccess::Development);

        // A scripted record is refused and mints no task.
        let error =
            continue_child(&engine.service.runtime, ROOT, &scripted, seed("Scripted")).unwrap_err();
        let ContinueError::Refused(LegacyRefusal::Script) = &error else {
            panic!("expected Refused(Script), got {error}")
        };
        let collection = engine.service.runtime.task_collection(ROOT).unwrap();
        assert_eq!(collection.snapshot().tasks.len(), 2);

        // The background landed as the task's own document, outside the
        // frame.
        assert_eq!(
            collection
                .task_background(&first.task.task_id)
                .unwrap()
                .as_deref(),
            Some(&b"the read-only prefix"[..])
        );
    }

    /// AC-01 (repeat): a repeat query returns the indexed task and
    /// creates nothing — the collection frame does not move.
    #[test]
    fn orchestration_legacy_repeating_a_query_returns_the_same_task_without_creating_one() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path());
        register_root(&engine, ROOT);
        let legacy = doc(ROOT, "01");
        spawn_child(
            dir.path(),
            ROOT,
            &legacy,
            vec![chip(
                "spawn-1",
                call("Agent", Some(badge("explorer"))),
                Some(&legacy),
                Some(SubagentStatus::Done),
            )],
        );
        write_history_call(dir.path(), ROOT, "spawn-1", "explorer", false);
        let seed = LegacySeed {
            title: "Search box".into(),
            objective: "Follow up".into(),
            criteria: vec![],
            background: Vec::new(),
        };
        let runtime = &engine.service.runtime;
        let first = continue_child(runtime, ROOT, &legacy, seed.clone()).unwrap();
        assert!(first.created);
        let collection = runtime.task_collection(ROOT).unwrap();
        let after_first = collection.snapshot();
        assert_eq!(after_first.tasks.len(), 1);

        let again = continue_child(runtime, ROOT, &legacy, seed).unwrap();
        assert!(!again.created);
        assert_eq!(again.task.task_id, first.task.task_id);
        assert_eq!(collection.snapshot(), after_first);

        // Reopening the collection sees exactly the one task.
        let reopened =
            crate::orchestration::store::TaskCollection::open(&runtime.data_dir, ROOT).unwrap();
        assert_eq!(reopened.snapshot(), after_first);
    }

    /// The records a REAL parent Turn persists — the sanitized spawn chip
    /// in its transcript, the full arguments in its History, the child's
    /// result file — verify end to end, for an ordinary explorer and for a
    /// structured child. This is the fixture-shape check: a hand-written
    /// record that drifted from what the engine writes fails here.
    #[tokio::test]
    async fn orchestration_legacy_a_real_child_record_verifies_end_to_end() {
        use crate::test_rpc::{Fixture, ScriptedProvider, ScriptedReply};

        let fixture = Fixture::new();
        let provider = ScriptedProvider::new(vec![
            ScriptedReply::tool_call(
                "spawn-1",
                "Agent",
                json!({
                    "subagent_type": "explorer",
                    "description": "Inspect assigned files",
                    "prompt": "Investigate the module"
                }),
            ),
            ScriptedReply::text("Child findings"),
            ScriptedReply::tool_call(
                "spawn-2",
                "Agent",
                json!({
                    "subagent_type": "explorer",
                    "description": "Risks",
                    "prompt": "Assess the risks",
                    "output_schema": json!({
                        "type": "object",
                        "properties": {"risk": {"type": "string"}},
                        "required": ["risk"]
                    })
                }),
            ),
            ScriptedReply::tool_call("submit-1", "submit_result", json!({"risk": "low"})),
            ScriptedReply::text("Parent done"),
        ]);
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        let (_, mut sessions) = crate::test_rpc::subscribe(&engine, ROOT).await;
        crate::test_rpc::run_prompt(&engine, ROOT, &fixture.cwd(), "Delegate").await;
        crate::test_rpc::wait_for_session_status(&mut sessions, ROOT, "idle").await;

        let runtime = &engine.service.runtime;
        let doc_of = |chip_id: &str| {
            let entries = runtime
                .loaded_chat(ROOT)
                .unwrap()
                .transcript
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            entries
                .iter()
                .flat_map(|entry| &entry.parts)
                .find_map(|part| match part {
                    MessagePart::Tool {
                        id,
                        subagent_ref: Some(doc),
                        ..
                    } if id == chip_id => Some(doc.clone()),
                    _ => None,
                })
                .unwrap()
        };

        // The ordinary explorer: the settled `.txt` result proves the
        // contract ruled out.
        let explorer = doc_of("spawn-1");
        let verified = verify(runtime, ROOT, &explorer).unwrap();
        assert_eq!(verified.role, "explorer");
        assert_eq!(verified.access, TaskAccess::Investigation);
        assert_eq!(verified.tool_id, "spawn-1");
        assert_eq!(verified.status, SubagentStatus::Done);

        // Without the result file, the parent History's full arguments
        // decide — the same verdict through the second mechanism.
        let result = subagents::directory(&runtime.data_dir, ROOT)
            .join("results")
            .join(format!("{explorer}.txt"));
        std::fs::remove_file(&result).unwrap();
        let verified = verify(runtime, ROOT, &explorer).unwrap();
        assert_eq!(verified.access, TaskAccess::Investigation);

        // The structured child: refused through its delivered `.json`
        // result, and — without it — through its History arguments.
        let structured = doc_of("spawn-2");
        let error = verify(runtime, ROOT, &structured).unwrap_err();
        assert_eq!(error, LegacyRefusal::Structured);
        let result = subagents::directory(&runtime.data_dir, ROOT)
            .join("results")
            .join(format!("{structured}.json"));
        std::fs::remove_file(&result).unwrap();
        let error = verify(runtime, ROOT, &structured).unwrap_err();
        assert_eq!(error, LegacyRefusal::Structured);
    }

    /// The doc id a spawn chip names, polled — for a fan-out or workflow
    /// item the ref lands only when the child settles (the run lives off
    /// the Turn, so no session status marks its progress).
    async fn settled_doc(runtime: &AgentRuntime, root: &str, chip_id: &str) -> String {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if let Some(chat) = runtime.loaded_chat(root) {
                    let entries = chat
                        .transcript
                        .read()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    if let Some(doc) =
                        entries
                            .iter()
                            .flat_map(|entry| &entry.parts)
                            .find_map(|part| match part {
                                MessagePart::Tool {
                                    id,
                                    subagent_ref: Some(doc),
                                    ..
                                } if id == chip_id => Some(doc.clone()),
                                _ => None,
                            })
                    {
                        return doc;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("chip {chip_id} never settled onto a document"))
    }

    /// The REAL records a fan-out leaves — the container call with its
    /// `items` argument, one display chip per item with its own settled
    /// ref — verify end to end: each item resolves through the real
    /// container and carries the role's ceiling.
    #[tokio::test]
    async fn orchestration_legacy_a_real_fanout_verifies_through_the_real_container() {
        use crate::test_rpc::{Fixture, ScriptedProvider, ScriptedReply};

        let fixture = Fixture::new();
        let provider = ScriptedProvider::new(vec![
            ScriptedReply::tool_call(
                "spawn-1",
                "Agent",
                json!({
                    "subagent_type": "explorer",
                    "description": "Audit {{item}}",
                    "prompt": "Audit the {{item}} module",
                    "items": ["auth", "billing"]
                }),
            ),
            ScriptedReply::text("Parent done"),
        ])
        .with_chat_script(
            "Audit the auth module",
            vec![ScriptedReply::text("Auth findings")],
        )
        .with_chat_script(
            "Audit the billing module",
            vec![ScriptedReply::text("Billing findings")],
        );
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        let (_, mut sessions) = crate::test_rpc::subscribe(&engine, ROOT).await;
        crate::test_rpc::run_prompt(&engine, ROOT, &fixture.cwd(), "Fan out").await;
        crate::test_rpc::wait_for_session_status(&mut sessions, ROOT, "idle").await;

        let runtime = &engine.service.runtime;
        for chip in ["spawn-1#item-0", "spawn-1#item-1"] {
            let item = settled_doc(runtime, ROOT, chip).await;
            let verified = verify(runtime, ROOT, &item).unwrap();
            assert_eq!(verified.access, TaskAccess::Investigation);
            assert_eq!(verified.role, "explorer");
            assert_eq!(verified.tool_id, "spawn-1", "the container is the anchor");
            assert_eq!(verified.status, SubagentStatus::Done);
        }
    }

    /// The REAL records a workflow run leaves — the `Workflow:` container
    /// chip and its item chips — refuse their children: a script child is
    /// not continuable, whatever its chip looks like.
    #[tokio::test]
    async fn orchestration_legacy_a_real_workflow_child_is_not_continuable() {
        use crate::test_rpc::{Fixture, ScriptedProvider, ScriptedReply};

        let fixture = Fixture::new();
        let provider = ScriptedProvider::new(vec![
            ScriptedReply::tool_call(
                "wf-1",
                "Workflow",
                json!({
                    "name": "audit",
                    "plan": {"steps": [{"id": "s", "title": "Run"}]},
                    "script": "return await agent('Audit the module', { step: 's' });",
                    "args": {}
                }),
            ),
            ScriptedReply::text("Started; I'll wait for the report."),
            ScriptedReply::text("The audit came back."),
        ])
        .with_chat_script(
            "Audit the module",
            vec![ScriptedReply::text("Module findings")],
        );
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        crate::test_rpc::run_workflow_prompt(&engine, ROOT, &fixture.cwd(), "Audit the repo").await;
        // Launcher rounds, the child, then the report Turn.
        crate::test_rpc::wait_for_requests(&provider, 4).await;

        let runtime = &engine.service.runtime;
        let scripted = settled_doc(runtime, ROOT, "wf-1#item-0").await;
        let error = verify(runtime, ROOT, &scripted).unwrap_err();
        assert_eq!(error, LegacyRefusal::Script);
    }

    /// Two first continuations racing for the same document land on one
    /// task: exactly one creates it, the other returns the winner's task
    /// like a repeat query — the store refuses the double-create and the
    /// loser re-reads the index instead of surfacing the refusal.
    #[test]
    fn orchestration_legacy_concurrent_first_continuations_land_on_one_task() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path());
        register_root(&engine, ROOT);
        let legacy = doc(ROOT, "01");
        spawn_child(
            dir.path(),
            ROOT,
            &legacy,
            vec![chip(
                "spawn-1",
                call("Agent", Some(badge("explorer"))),
                Some(&legacy),
                Some(SubagentStatus::Done),
            )],
        );
        write_history_call(dir.path(), ROOT, "spawn-1", "explorer", false);
        let seed = || LegacySeed {
            title: "Search box".into(),
            objective: "Follow up".into(),
            criteria: vec![],
            background: Vec::new(),
        };

        let runtime = engine.service.runtime.clone();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let (first, second) = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..2 {
                let runtime = runtime.clone();
                let barrier = barrier.clone();
                let doc = legacy.clone();
                handles.push(scope.spawn(move || {
                    barrier.wait();
                    continue_child(&runtime, ROOT, &doc, seed())
                }));
            }
            let mut results = handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect::<Vec<_>>();
            (results.remove(0), results.remove(0))
        });
        let first = first.unwrap();
        let second = second.unwrap();
        let (created, found) = if first.created {
            (first, second)
        } else {
            (second, first)
        };
        assert!(created.created, "exactly one continuation creates the task");
        assert!(!found.created, "the loser returns the winner's task");
        assert_eq!(created.task.task_id, found.task.task_id);
        let collection = engine.service.runtime.task_collection(ROOT).unwrap();
        assert_eq!(collection.snapshot().tasks.len(), 1);
    }
}
