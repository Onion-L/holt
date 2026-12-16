//! The orchestration task surface (dynamic-orchestration tech design §3.8):
//! create or find the one task a finished child continues into, command a
//! single task or the root's task collection, and subscribe to the task
//! list and one task's messages. The engine validates root ownership, the
//! legacy record's role, the requestId, and the target revision; the UI
//! only calls RPC.
//!
//! Targets are single-kind: the task-level actions carry a `taskId`, the
//! collection-level actions do not — a mixed target is not a shape this
//! wire can express, and the engine refuses what it does not serve yet
//! (`RpcErrorCode::UnsupportedAction`) rather than guessing.

use serde::{Deserialize, Serialize};

/// `CreateChatTask` params: `chatId`、`requestId`、来源、首条内容. This
/// slice serves the `legacyChild` continuation — the only source whose
/// eligibility the engine can verify from finished records; the root and
/// same-root-task sources arrive with the side-chat slices and are refused
/// as unsupported until then.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateChatTaskRequest {
    pub chat_id: String,
    /// Deduplicates the first send: a replay with the same id and payload
    /// returns the original receipt and changes nothing.
    pub request_id: String,
    pub source: holt_proto::TaskSource,
    /// The first message — the task's opening ask. On a task the source
    /// already continues into, it is delivered as an ordinary supplement.
    pub message: String,
    /// The list label. Defaults to a derived label when absent.
    #[serde(default)]
    pub title: Option<String>,
    /// The current objective. Defaults to the first message.
    #[serde(default)]
    pub objective: Option<String>,
    #[serde(default)]
    pub criteria: Vec<String>,
    /// The model the first run rides — resolved at send time, the way a
    /// turn send resolves its own.
    pub provider: String,
    pub model: String,
    #[serde(default)]
    pub reasoning: Option<holt_proto::ReasoningLevel>,
}

/// `CreateChatTask` reply: the task (the same one a repeat query returns),
/// whether this call created it, the record's requirements version, and
/// the snapshot boundary the inherited background was cut at — read from
/// the task's STORED background document, so a repeat query reports the
/// cut its storage already holds, never a fresh capture nothing stored.
/// Absent when the task carries no inherited context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateChatTaskReply {
    pub task_id: String,
    pub created: bool,
    pub revision: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_boundary: Option<TaskSourceBoundary>,
}

/// Where an inherited background was cut from its source — the wire echo of
/// the boundary the engine stores beside the background document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskSourceBoundary {
    pub source: holt_proto::TaskSource,
    /// The capture wall clock (UTC epoch milliseconds).
    pub captured_at: i64,
    /// How many messages the source's effective History held when captured.
    pub source_messages: usize,
    /// The newest captured message's timestamp, when the source held any.
    pub last_message_at: Option<i64>,
}

/// One `WatchChatTasks` frame: the full snapshot first (`seq` 0), then a
/// refreshed frame per change with the next sequence number. `seq` counts
/// frames within one subscription; `collectionVersion` is the store's
/// committed frame version at emit time, so a consumer can tell a
/// collection change from a continuable-records refresh.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskListFrame {
    pub chat_id: String,
    pub seq: u64,
    pub collection_version: u64,
    /// The root's parallel limit (dynamic-orchestration §3.5, PRD §8:
    /// 默认 3，可调 1–8) — the value the task list renders.
    pub parallel_runs: usize,
    pub tasks: Vec<TaskListTask>,
    /// The finished child records this root can continue (the right pane's
    /// entries): ended document ids, the continuation ceiling, and the task
    /// each is already bound to. References only — never the old message
    /// bodies; the first send re-verifies the record.
    pub continuable: Vec<ContinuableLegacyDoc>,
}

/// One task row: the record's summary plus the spend the root ledger
/// attributes to it (§3.7: 列表按引用汇总 — grouped from the ledger, never
/// a second ledger).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskListTask {
    #[serde(flatten)]
    pub summary: holt_proto::TaskSummary,
    pub usage: TaskUsageSummary,
}

/// A task's booked spend, summed from the root chat's ledger by stamp.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskUsageSummary {
    /// The gross token count (input + output + both cache fields) across
    /// the task's records.
    pub gross_tokens: u64,
    /// How many records the sums came from.
    pub records: u64,
}

/// A finished ordinary child record the root can continue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContinuableLegacyDoc {
    /// The finished child document (`{rootChatId}--sub--{uuid}`).
    pub doc_id: String,
    /// The verified role (`explorer` or `worker`), when the record still
    /// proves it — a bound task's record may have been pruned since.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// The continuation ceiling the record (or its bound task) carries.
    pub access: holt_proto::TaskAccess,
    /// The task the document already continues into, when one exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
}

/// `CommandChatTask` params: `chatId`、`requestId`、动作及参数. The action
/// names its target kind — task-level actions carry `taskId` and the
/// `targetRevision` the caller's view was built from, collection-level
/// actions carry none.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatTaskCommandRequest {
    pub chat_id: String,
    pub request_id: String,
    #[serde(flatten)]
    pub action: ChatTaskAction,
}

/// One task or collection command. The tagged shape makes a mixed target
/// unrepresentable: a task action always names its task and its target
/// revision, a collection action never does.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ChatTaskAction {
    /// Deliver a supplement to a working or queued task. Deduplicated by
    /// `requestId` in [`ChatTaskCommandRequest`]: a replay returns the
    /// original receipt.
    Send {
        task_id: String,
        target_revision: u32,
        payload: String,
        /// The model a follow-up turn rides when no absorb boundary
        /// reaches the supplement — resolved at send time.
        provider: String,
        model: String,
        #[serde(default)]
        reasoning: Option<holt_proto::ReasoningLevel>,
    },
    /// Stop a task: the flag lands first, queued work is withdrawn, the
    /// live turn is cancelled and its cleanup waited out. Idempotent at
    /// the rest states.
    Stop {
        task_id: String,
        target_revision: u32,
    },
    /// Reopen a stopped, failed, interrupted, or passed task on the same
    /// record — the explicit continue.
    Continue {
        task_id: String,
        target_revision: u32,
        provider: String,
        model: String,
        #[serde(default)]
        reasoning: Option<holt_proto::ReasoningLevel>,
    },
    /// The collection's parallel limit (dynamic-orchestration §3.5).
    /// Declared here so the target kinds stay distinct on the wire; the
    /// engine refuses it until the task-list slice serves it.
    SetParallelRuns { runs: usize },
    /// The root's overall check (dynamic-orchestration §3.7). Refused
    /// until the review slice serves it.
    OverallCheck {},
}

/// `CommandChatTask` reply: the record as the action left it, plus the
/// acknowledged input for a send.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatTaskCommandReply {
    pub task: holt_proto::TaskSummary,
    /// The input a send landed as (the delivery receipt's stable id);
    /// absent on the other actions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_id: Option<String>,
}

/// `WatchTaskMessages` params: `chatId`、`taskId`. The task must belong to
/// the chat — a task of another root is refused. The frames reuse the
/// transcript watch contract (`WatchDocMessages`): a full reset first,
/// then per-entry deltas with stable ids; a continued legacy child's
/// finished document rides as the read-only prefix.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WatchTaskMessagesRequest {
    pub chat_id: String,
    pub task_id: String,
}

/// `WatchChatTasks` params: `chatId`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WatchChatTasksRequest {
    pub chat_id: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The wire shapes are camelCase throughout, and the tagged action
    /// keeps task-level and collection-level targets distinct.
    #[test]
    fn orchestration_requests_round_trip_through_camel_case() {
        let create: CreateChatTaskRequest = serde_json::from_value(json!({
            "chatId": "chat-1",
            "requestId": "req-1",
            "source": {"kind": "legacyChild", "docId": "doc-1"},
            "message": "Follow up",
            "criteria": ["quotes the findings"],
            "provider": "openai",
            "model": "openai/gpt-5.4"
        }))
        .unwrap();
        assert_eq!(create.chat_id, "chat-1");
        assert_eq!(create.request_id, "req-1");
        assert_eq!(
            create.source,
            holt_proto::TaskSource::LegacyChild {
                doc_id: "doc-1".into()
            }
        );
        assert_eq!(create.criteria, vec!["quotes the findings".to_owned()]);
        assert_eq!(create.title, None);
        assert_eq!(create.reasoning, None);

        let send: ChatTaskCommandRequest = serde_json::from_value(json!({
            "chatId": "chat-1",
            "requestId": "req-2",
            "kind": "send",
            "taskId": "task-1",
            "targetRevision": 1,
            "payload": "the supplement",
            "provider": "openai",
            "model": "openai/gpt-5.4"
        }))
        .unwrap();
        assert_eq!(
            send.action,
            ChatTaskAction::Send {
                task_id: "task-1".into(),
                target_revision: 1,
                payload: "the supplement".into(),
                provider: "openai".into(),
                model: "openai/gpt-5.4".into(),
                reasoning: None,
            }
        );

        let stop: ChatTaskCommandRequest = serde_json::from_value(json!({
            "chatId": "chat-1",
            "requestId": "req-3",
            "kind": "stop",
            "taskId": "task-1",
            "targetRevision": 2
        }))
        .unwrap();
        assert_eq!(
            stop.action,
            ChatTaskAction::Stop {
                task_id: "task-1".into(),
                target_revision: 2
            }
        );

        // A collection-level action carries no task target; a task id
        // cannot even be spelled next to one.
        let runs: ChatTaskCommandRequest = serde_json::from_value(json!({
            "chatId": "chat-1",
            "requestId": "req-4",
            "kind": "setParallelRuns",
            "runs": 3
        }))
        .unwrap();
        assert_eq!(runs.action, ChatTaskAction::SetParallelRuns { runs: 3 });
        assert!(
            serde_json::from_value::<ChatTaskCommandRequest>(json!({
                "chatId": "chat-1",
                "requestId": "req-5",
                "kind": "nope"
            }))
            .is_err(),
            "an unknown action must not decode"
        );
    }

    /// The frame serializes camelCase — flattened summary fields included —
    /// and an unbound continuable doc omits its absent fields.
    #[test]
    fn orchestration_frames_serialize_camel_case() {
        let frame = TaskListFrame {
            chat_id: "chat-1".into(),
            seq: 0,
            collection_version: 7,
            parallel_runs: 3,
            tasks: vec![TaskListTask {
                summary: holt_proto::TaskSummary {
                    root_chat_id: "chat-1".into(),
                    task_id: "task-1".into(),
                    title: "Search box".into(),
                    source: holt_proto::TaskSource::LegacyChild {
                        doc_id: "doc-1".into(),
                    },
                    created_by: holt_proto::TaskCreator::User,
                    access: holt_proto::TaskAccess::Investigation,
                    managed: false,
                    revision: 1,
                    attempt: 0,
                    phase: holt_proto::TaskPhase::Idle,
                    waiting_for: None,
                    run_id: None,
                    archived: false,
                    inbox: holt_proto::TaskInboxDigest::default(),
                    outcome: None,
                    review: None,
                    report_id: None,
                },
                usage: TaskUsageSummary {
                    gross_tokens: 122,
                    records: 1,
                },
            }],
            continuable: vec![ContinuableLegacyDoc {
                doc_id: "doc-1".into(),
                role: Some("explorer".into()),
                access: holt_proto::TaskAccess::Investigation,
                task_id: None,
            }],
        };
        let value = serde_json::to_value(&frame).unwrap();
        assert_eq!(value["chatId"], "chat-1");
        assert_eq!(value["collectionVersion"], 7);
        assert_eq!(value["parallelRuns"], 3);
        assert_eq!(value["tasks"][0]["taskId"], "task-1");
        assert_eq!(value["tasks"][0]["usage"]["grossTokens"], 122);
        assert_eq!(value["continuable"][0]["docId"], "doc-1");
        assert_eq!(value["continuable"][0]["role"], "explorer");
        assert!(
            value["continuable"][0].get("taskId").is_none(),
            "an absent binding is omitted, not null"
        );

        // A Rust client decodes the frame back exactly (the UI watch is the
        // first one; its decode seam needs DeserializeOwned).
        let round: TaskListFrame = serde_json::from_value(value).unwrap();
        assert_eq!(round, frame);
    }
}
