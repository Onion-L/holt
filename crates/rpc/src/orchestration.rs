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

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// `CreateChatTask` params: `chatId`、`requestId`、来源、首条内容. Three
/// sources are served: the `legacyChild` continuation (eligibility
/// verified from finished records), the `root` side chat (task 13: the
/// main chat's own context, captured at first send), and the `task` source
/// (task 25: a new task opened from another task of the SAME root — the
/// source's own conversation is captured, and every fresh requestId mints
/// a new peer). No field names a working directory — the task follows the
/// main chat's own, and a forged one has nothing to act on.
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskSourceBoundary {
    pub source: holt_proto::TaskSource,
    /// The capture wall clock (UTC epoch milliseconds).
    pub captured_at: i64,
    /// How many messages the source's effective History held when captured.
    pub source_messages: usize,
    /// The newest captured message's timestamp, when the source held any.
    pub last_message_at: Option<i64>,
    /// What the capture left out or found open (task 26 shows these beside
    /// a new task's source): a compacted source, a background cut to the
    /// executor's window, calls the source still had open. Kinds, not
    /// copy — the client renders its own. Absent when nothing was amiss.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<holt_proto::SourceNotice>,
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
    /// The root's attention counts (task 15) — what the chat header's
    /// badge and the task list's summary line render without re-deriving
    /// them: work in flight, waits only the user can lift (an approval, a
    /// question, a conflict, a check owed), queued work, failures, and
    /// tasks with an unread result. Computed from the rows, so a
    /// reconnected first frame counts exactly what the one before it did.
    pub counts: TaskCounts,
    /// The root's undecided write conflicts (task 22), oldest first —
    /// the decision cards of the root's tasks. A ruling, or a stop of the
    /// refused task, takes one out.
    #[serde(default)]
    pub conflicts: Vec<TaskConflict>,
    /// The root's booked task spend in total — the ledger's task-stamped
    /// records summed, the same figures the rows carry.
    pub usage: TaskUsageSummary,
}

/// The root's attention counts (task 15).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskCounts {
    /// Tasks running, stopping, reworking, or under review.
    pub running: u32,
    /// Tasks waiting on the user: an approval, an answer, a conflict
    /// decision, another decision, or a check owed.
    pub waiting: u32,
    /// Tasks waiting on the system: a slot, a prerequisite, a file lock.
    pub queued: u32,
    /// Tasks whose last run failed.
    pub failed: u32,
    /// Tasks whose latest event sits past the read cursor.
    pub unread: u32,
    /// Undecided write conflicts of the root's tasks (task 22) — the
    /// decision cards a frame carries.
    pub conflicts: u32,
}

impl TaskCounts {
    /// Count a frame's unarchived rows. The same classification the UI's
    /// badge applies, owned by the engine so both ends agree.
    pub fn of(tasks: &[TaskListTask]) -> Self {
        use holt_proto::{TaskPhase, TaskWaitReason};
        let mut counts = Self::default();
        for row in tasks.iter().filter(|row| !row.summary.archived) {
            let summary = &row.summary;
            match summary.phase {
                TaskPhase::Running
                | TaskPhase::Stopping
                | TaskPhase::Reworking
                | TaskPhase::Reviewing => counts.running += 1,
                TaskPhase::PendingCheck => counts.waiting += 1,
                TaskPhase::Waiting => match summary.waiting_for.as_ref() {
                    Some(
                        TaskWaitReason::Approval
                        | TaskWaitReason::Question { .. }
                        | TaskWaitReason::Conflict
                        | TaskWaitReason::User,
                    ) => counts.waiting += 1,
                    _ => counts.queued += 1,
                },
                TaskPhase::Failed => counts.failed += 1,
                _ => {}
            }
            if summary.is_unread() {
                counts.unread += 1;
            }
        }
        counts
    }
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
    /// original receipt. On a task waiting for the user's check (task 24)
    /// the send IS the user's "keep revising": the note goes in as a
    /// supplement and a rework pass on the same objective is queued.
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
    /// The collection's parallel limit (dynamic-orchestration §3.5, task
    /// 15): 1–8, clamped by the engine — an out-of-range value is refused
    /// with nothing changed. Lowering never kills a running task; the
    /// limit is this root's alone.
    SetParallelRuns { runs: usize },
    /// Archive a task (task 15): hide a stopped, undecided-nothing
    /// conversation from the list. Open only to a record at rest with no
    /// unprocessed supplements and no check owed; never deletes history.
    Archive {
        task_id: String,
        target_revision: u32,
    },
    /// Bring an archived task back to the list.
    Unarchive {
        task_id: String,
        target_revision: u32,
    },
    /// Advance the user's read cursor to the task's current event (task
    /// 15). An id from an older frame than the task's latest event is a
    /// no-op — the newer event stays unread.
    MarkRead { task_id: String, event_id: String },
    /// Hand a user-confirmed conclusion to the main chat (task 16): ONLY
    /// `payload` — the text the user edited and confirmed — goes, as an
    /// ordinary message on the main chat's queue (it queues behind a live
    /// Turn the way any send does). Nothing else leaves the task: no
    /// discussion text, no approvals, no attachments, and the task's
    /// management never changes. The MAIN chat's own stored configuration
    /// sends it — no model fields ride the action. Deduplicated by
    /// `requestId`.
    Share {
        task_id: String,
        target_revision: u32,
        payload: String,
    },
    /// Rule on one of the task's write conflicts (task 22): the refused
    /// change is applied onto the current content (`takeMine`) or dropped
    /// for good (`keepTheirs`, with an optional note the task reads).
    /// `targetRevision` is the task's requirements version and
    /// `conflictId` names the card; a conflict is decided once — a replay
    /// of the same `requestId` reports the first outcome, and any other
    /// answer for a decided conflict is refused. A "take mine" is checked
    /// against the file first: one that moved since the conflict was
    /// recorded is refused with nothing written.
    ResolveConflict {
        task_id: String,
        target_revision: u32,
        conflict_id: String,
        ruling: ConflictRuling,
        #[serde(default)]
        note: Option<String>,
    },
    /// Accept the finished work of a managed task waiting for the user's
    /// check (task 24): the check closes as passed at the revision the
    /// user saw. Refused anywhere else — a task still working, or one
    /// with supplements no run read yet.
    AcceptCheck {
        task_id: String,
        target_revision: u32,
    },
    /// The root's overall check (dynamic-orchestration §3.7). Refused
    /// until the review slice serves it.
    OverallCheck {},
}

/// The user's decision on a write conflict (task 22).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ConflictRuling {
    /// The change on disk stays; the refused change is not made.
    KeepTheirs,
    /// The refused change is made — onto the current content.
    TakeMine,
}

/// `CommandChatTask` reply: the record as the action left it, plus the
/// acknowledged input for a send, plus the share's landing for a share,
/// plus what a conflict ruling did.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatTaskCommandReply {
    pub task: holt_proto::TaskSummary,
    /// The input a send landed as (the delivery receipt's stable id);
    /// absent on the other actions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_id: Option<String>,
    /// A share's landing (task 16): the main-chat message id the
    /// conclusion was queued under — the identity a replay reports.
    /// Absent on the other actions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared: Option<SharedReceipt>,
    /// A ruling's outcome (task 22). Absent on the other actions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ruled: Option<ConflictReceipt>,
}

/// What a conflict ruling did (task 22): whether "take mine" was written.
/// A parked write it woke may still be landing its change when `applied`
/// reads false — the ruling waited for it and it did not report in time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConflictReceipt {
    pub conflict_id: String,
    pub ruling: ConflictRuling,
    pub applied: bool,
}

/// One side of a write conflict as a decision card shows it (task 22).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConflictSide {
    /// Who: a task's or a chat's title, or the writer the engine knows.
    pub label: String,
    /// What the side meant to change — a short engine-authored excerpt,
    /// never the file.
    pub change: String,
}

/// One undecided write conflict of the root (task 22) — a decision
/// card's data. Only conflicts a task of this root was refused into ride
/// the frame: they are the ones a task tab shows and a ruling addresses.
/// Short text and references only — the three file versions are evidence
/// objects in the root's store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskConflict {
    pub id: String,
    /// The task whose write was refused — the tab that shows the card.
    pub task_id: String,
    pub path: PathBuf,
    /// What the refused side meant to change.
    pub mine: ConflictSide,
    /// The change on disk, when it can be attributed; `None` for a change
    /// outside the app.
    pub theirs: Option<ConflictSide>,
    /// The disputed lines, as shown to the user.
    pub lines: String,
    /// A write of the task is frozen on it right now, waiting for the
    /// decision; otherwise the task went on and left the conflict open.
    pub waiting: bool,
    pub at: i64,
}

/// Where a shared conclusion landed on the main chat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedReceipt {
    pub message_id: String,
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

        // A conflict ruling names its task, the card, and the decision
        // (task 22); an unknown decision is not a request.
        let ruling: ChatTaskCommandRequest = serde_json::from_value(json!({
            "chatId": "chat-1",
            "requestId": "req-4",
            "kind": "resolveConflict",
            "taskId": "task-1",
            "targetRevision": 2,
            "conflictId": "conflict-1",
            "ruling": "takeMine"
        }))
        .unwrap();
        assert_eq!(
            ruling.action,
            ChatTaskAction::ResolveConflict {
                task_id: "task-1".into(),
                target_revision: 2,
                conflict_id: "conflict-1".into(),
                ruling: ConflictRuling::TakeMine,
                note: None,
            }
        );
        let noted: ChatTaskCommandRequest = serde_json::from_value(json!({
            "chatId": "chat-1",
            "requestId": "req-5",
            "kind": "resolveConflict",
            "taskId": "task-1",
            "targetRevision": 2,
            "conflictId": "conflict-1",
            "ruling": "keepTheirs",
            "note": "the setting goes"
        }))
        .unwrap();
        assert_eq!(
            noted.action,
            ChatTaskAction::ResolveConflict {
                task_id: "task-1".into(),
                target_revision: 2,
                conflict_id: "conflict-1".into(),
                ruling: ConflictRuling::KeepTheirs,
                note: Some("the setting goes".into()),
            }
        );
        assert!(
            serde_json::from_value::<ChatTaskCommandRequest>(json!({
                "chatId": "chat-1",
                "requestId": "req-6",
                "kind": "resolveConflict",
                "taskId": "task-1",
                "targetRevision": 2,
                "conflictId": "conflict-1",
                "ruling": "maybe"
            }))
            .is_err()
        );

        // Accepting a finished task's check names the task and the
        // revision the user saw (task 24).
        let accepted: ChatTaskCommandRequest = serde_json::from_value(json!({
            "chatId": "chat-1",
            "requestId": "req-7",
            "kind": "acceptCheck",
            "taskId": "task-1",
            "targetRevision": 3
        }))
        .unwrap();
        assert_eq!(
            accepted.action,
            ChatTaskAction::AcceptCheck {
                task_id: "task-1".into(),
                target_revision: 3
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
                    event: None,
                    read_cursor: None,
                    managed_summary: None,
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
            counts: TaskCounts::default(),
            usage: TaskUsageSummary {
                gross_tokens: 122,
                records: 1,
            },
            conflicts: Vec::new(),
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

    /// A frame's conflict cards are camelCase with both sides' short text,
    /// and a frame from before they existed decodes with none — as does a
    /// reply without a ruling.
    #[test]
    fn orchestration_conflict_cards_and_rulings_round_trip() {
        let frame: TaskListFrame = serde_json::from_value(json!({
            "chatId": "chat-1",
            "seq": 0,
            "collectionVersion": 4,
            "parallelRuns": 3,
            "tasks": [],
            "continuable": [],
            "counts": { "running": 0, "waiting": 1, "queued": 0, "failed": 0, "unread": 0, "conflicts": 1 },
            "usage": { "grossTokens": 0, "records": 0 },
            "conflicts": [{
                "id": "conflict-1",
                "taskId": "task-1",
                "path": "/work/settings.toml",
                "mine": { "label": "Keep the setting", "change": "replace \"debug = true\" with \"debug = false\"" },
                "theirs": { "label": "Remove debug", "change": "- debug = true" },
                "lines": "after line 1",
                "waiting": true,
                "at": 7
            }]
        }))
        .unwrap();
        assert_eq!(frame.counts.conflicts, 1);
        assert_eq!(frame.conflicts.len(), 1, "one card");
        let conflict = &frame.conflicts[0];
        assert_eq!(conflict.task_id, "task-1");
        assert_eq!(
            conflict.theirs.as_ref().map(|side| side.label.as_str()),
            Some("Remove debug")
        );
        assert!(conflict.waiting);
        let wire = serde_json::to_value(&frame).unwrap();
        assert_eq!(wire["conflicts"][0]["taskId"], "task-1");
        assert!(
            wire.as_object()
                .unwrap()
                .keys()
                .all(|key| !key.contains('_')),
            "{wire}"
        );

        let before: TaskListFrame = serde_json::from_value(json!({
            "chatId": "chat-1",
            "seq": 0,
            "collectionVersion": 4,
            "parallelRuns": 3,
            "tasks": [],
            "continuable": [],
            "counts": { "running": 0, "waiting": 0, "queued": 0, "failed": 0, "unread": 0, "conflicts": 0 },
            "usage": { "grossTokens": 0, "records": 0 }
        }))
        .unwrap();
        assert!(before.conflicts.is_empty());

        let reply = serde_json::to_value(ChatTaskCommandReply {
            task: holt_proto::ChatTask::new(
                "chat-1".into(),
                "task-1".into(),
                holt_proto::TaskSeed {
                    title: "T".into(),
                    source: holt_proto::TaskSource::Root,
                    source_revision: 0,
                    created_by: holt_proto::TaskCreator::User,
                    access: holt_proto::TaskAccess::Investigation,
                    managed: false,
                    objective: String::new(),
                    criteria: Vec::new(),
                    depends_on: Vec::new(),
                },
            )
            .summary(),
            input_id: None,
            shared: None,
            ruled: Some(ConflictReceipt {
                conflict_id: "conflict-1".into(),
                ruling: ConflictRuling::TakeMine,
                applied: true,
            }),
        })
        .unwrap();
        assert_eq!(
            reply["ruled"],
            json!({ "conflictId": "conflict-1", "ruling": "takeMine", "applied": true })
        );
        assert!(reply.get("inputId").is_none() && reply.get("shared").is_none());
    }
}
