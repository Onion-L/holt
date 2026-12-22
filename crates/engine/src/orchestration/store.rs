//! The orchestration task collections' storage (dynamic-orchestration
//! tech design §3.2): per main chat, one collection under
//! `orchestration/<rootChatId>/` holding the versioned task metadata and
//! the send receipts in `state.json`, and per task under `tasks/<taskId>/`
//! the immutable starting background, the task's own documents — its
//! History and its transcript, both in the per-chat document formats
//! reused verbatim at a chat runtime's relative paths, so the task's run
//! environment ([`crate::orchestration::runtime`]) shares one History with
//! this store — supplement payloads (`inputs/<inputId>.txt`, the inbox
//! slice's delivered texts) and evidence blobs indexed by run. Large text,
//! patches, and command output never enter the state frame — the frame
//! carries references; the bytes live in the task's own documents.
//!
//! Every write goes through one [`TaskCollection`] — the single-writer
//! entry point. Its frame lock serializes the state-frame critical
//! sections, and each is bounded: validate against the live frame, land
//! the large object first, commit the reference with a temp file, sync,
//! and an atomic replace ([`crate::store::write_atomic`]), then bump the
//! frame version and publish the snapshot. No method holds the lock across
//! a model call, a disk scan, or a user wait, and none of them wait on a
//! user — a storage caller can always return immediately.
//!
//! Failure semantics: a large object (a background, an evidence blob)
//! lands before its reference is committed, so a failure leaves at most an
//! orphan file — never a half-registered task; a failed state-frame commit
//! rolls the in-memory frame back, so what reopen sees is exactly the last
//! committed frame, byte-for-byte. Orphan files are safe to clean up.
//!
//! Reads: a missing directory is a collection with no tasks
//! (`version` 0). A `state.json` that is unparsable, empty, or carries a
//! record that does not belong here (a forged cross-root reference, a
//! non-UUID task id, a duplicate, a frame that lost its task or receipt
//! records) keeps the original file untouched and refuses the collection:
//! writes are blocked until the file is repaired by hand, never silently
//! reset or quarantined aside.
//!
//! Deliberately out of this slice: the transcript watch's reading shape
//! (the task-message subscription reads the task's transcript document
//! through [`crate::orchestration::runtime`]'s layout) and the delete
//! fence's callers — the fence itself ([`TaskCollection::fence`], checked
//! by every write above) landed with the lifecycle slice, whose
//! [`crate::orchestration::lifecycle`] module stops tasks, continues
//! them, recovers records after a restart, and fences a root's task state
//! for deletion; the driver ([`crate::orchestration::driver`]) owns the
//! run tables the fence tears down; the RPC surface
//! (`crate::rpc::orchestration`) serves the create/command/watch methods
//! over this store.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::watch;

use holt_core::agent::types::AgentMessage;
use holt_proto::{
    ChatTask, EvidenceRef, TaskEvent, TaskEventKind, TaskPhase, TaskSeed, TaskSource,
    TaskWaitReason,
};
use holt_rpc::orchestration::{
    ReportVerdict, TaskReportFields, TaskReportRecord, TimelineIndexEntry, TimelineRecord,
    TimelineRecordKind, TimelineRecordStatus,
};

use crate::history::{self, HistoryEntry};
use crate::orchestration::model::{TaskAction, TaskStateMachine, TransitionError};
use crate::store::{id_is_path_safe, write_atomic};

/// Why a storage operation could not complete. Pure-store refusals only:
/// the state machine's own refusals ride [`StoreError::Transition`].
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// An id that would build a storage path was not path-safe. Refused
    /// before anything is touched — path escape is impossible, not sanitized.
    #[error("{kind} {id:?} is not path-safe; refusing to build a storage path from it")]
    PathUnsafe { kind: &'static str, id: String },
    /// The collection's `state.json` cannot be used: the original file is
    /// kept untouched and every write is refused until it is repaired by
    /// hand. Covers unparsable JSON, an empty file, and records that do
    /// not belong here (a forged cross-root reference, a non-UUID or
    /// duplicate task id, a legacy document continued by more than one
    /// task, a frame that lost its task or receipt records, a receipt
    /// naming a task the frame does not hold).
    #[error("the orchestration collection for root {root} is unusable and stays blocked: {reason}")]
    Corrupt { root: String, reason: String },
    #[error("task {0} is not registered in this collection")]
    UnknownTask(String),
    /// The legacy document already continues into another task of this
    /// collection — the `(rootChatId, legacyDocId)` index is unique, so a
    /// second task for it is never minted. The named task IS the
    /// continuation; find it instead of creating.
    #[error("legacy document {doc_id} already continues as task {task_id}")]
    LegacySourceTaken { doc_id: String, task_id: String },
    /// The requestId was answered before with different content. The
    /// original receipt stands; a new delivery mints a new requestId.
    #[error("request {0} was already answered with different content")]
    RequestConflict(String),
    /// The collection is fenced: its root chat is being deleted, and every
    /// write through any held Arc refuses from the fence on (§3.6 pt 5 —
    /// 先封住新动作). Reads stay open; the caller deletes the directory
    /// once the fence and the live-writer shutdown have landed.
    #[error("the orchestration collection for root {0} is fenced; its root chat is being deleted")]
    Fenced(String),
    /// The parallel limit a caller asked for is outside 1–8
    /// (dynamic-orchestration §3.5). Nothing changed.
    #[error("the parallel limit must be between 1 and {max}, not {requested}")]
    InvalidParallelRuns { requested: usize, max: usize },
    /// The record is not settled enough to archive (task 15): it still
    /// runs, waits, owes a check, or holds unprocessed supplements. The
    /// reason names which.
    #[error("task {task_id} cannot be archived: {reason}")]
    NotArchivable { task_id: String, reason: String },
    /// The dependency edges a seed names could not be established (task
    /// 27): a self-edge, a repeated edge, a target the creator cannot
    /// see, or a cycle through the collection's edges. Nothing was
    /// written. An edge naming a task outside this collection rides
    /// [`StoreError::UnknownTask`] — the same refusal a forged source
    /// takes.
    #[error("{0}")]
    DependencyRefused(#[from] crate::orchestration::dependencies::DependencyRefusal),
    #[error("{0}")]
    Transition(#[from] TransitionError),
    #[error("timeline record {0} is not registered in this collection")]
    UnknownTimeline(String),
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

impl From<StoreError> for crate::EngineError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::Io(io) => Self::Io(io),
            other => Self::Other(other.to_string()),
        }
    }
}

/// What a delivery receipted the first time — the ack a retried send
/// replays. Identifying pairs only: the payload text never lands here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryReceipt {
    pub task_id: String,
    pub input_id: String,
}

/// One committed collection state: the frame version (bumped on every
/// successful commit) and the full task records. Readers clone this; the
/// task-list watch ([`TaskCollection::subscribe`]) publishes one per commit.
#[derive(Debug, Clone, PartialEq)]
pub struct CollectionSnapshot {
    pub version: u64,
    pub tasks: Vec<ChatTask>,
}

/// The persisted `state.json` frame. Metadata only — no message bodies,
/// patches, or command output, so a whole-frame commit stays small and the
/// in-memory rollback anchor is cheap to clone. The task records are
/// bounded by the root's work; the receipts grow by one small line per
/// send (pruning lands with the slices that track consumption).
///
/// `tasks` and `receipts` are required on load (no serde default): the
/// writer always emits both, so a frame that lost them is damage, and
/// reading it as an empty collection would let the next commit overwrite
/// whatever the damage removed.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CollectionFrame {
    #[serde(default)]
    version: u64,
    tasks: Vec<ChatTask>,
    receipts: Vec<ReceiptRecord>,
    /// The root's parallel limit once a user set it (task 15); `None`
    /// keeps the default. Per root — switching chats never shares it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parallel_runs: Option<usize>,
    /// One share's dedup record per requestId (task 16): the payload
    /// fingerprint and the main-chat message the conclusion was queued
    /// under. A retried share replays that id and queues nothing twice.
    #[serde(default)]
    share_receipts: Vec<ShareReceiptRecord>,
    /// One dispatch tool call's dedup record (task 28), keyed by
    /// `(request_id, action)`. Replays return the recorded disposition
    /// without re-applying the mutation; mismatched parameters under
    /// the same `(request_id, action)` are refused.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tool_receipts: Vec<ToolReceiptRecord>,
    /// One ordinary main-chat send's route record per requestId (task 29):
    /// the destination chosen first, kept so a retry or restart never
    /// chooses another path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    send_records: Vec<SendRecord>,
    /// The main timeline's metadata index (task 31/32): ordered stable
    /// records with references only; bodies live under `timeline/`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    timeline: Vec<TimelineIndexEntry>,
    /// The consumption cursor into the main timeline: the highest seq a
    /// main request has absorbed. Monotonic.
    #[serde(default, skip_serializing_if = "is_zero")]
    timeline_cursor: u64,
    /// Published task reports (task 37): references only; bodies live under
    /// `reports/`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    report_index: Vec<ReportIndexEntry>,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// One report's index row in the state frame (task 37).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReportIndexEntry {
    report_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    task_id: Option<String>,
    revision: u32,
    run_id: String,
    verdict: ReportVerdict,
    timeline_id: String,
    at: i64,
}

/// The fields a new timeline record starts with (task 30/31/37); seq and
/// the committed index entry are assigned by the store.
#[derive(Debug, Clone)]
pub(crate) struct NewTimelineRecord {
    pub(crate) id: String,
    pub(crate) kind: TimelineRecordKind,
    pub(crate) request_id: Option<String>,
    pub(crate) task_id: Option<String>,
    pub(crate) report_id: Option<String>,
    pub(crate) prompt: Option<String>,
    pub(crate) supersedes: Option<String>,
    pub(crate) retry_of: Option<String>,
    pub(crate) at: i64,
    pub(crate) visible: bool,
    pub(crate) request: Option<holt_proto::RunRequest>,
}

/// Where an ordinary main-chat send was routed (task 29, §3.4): into the
/// chat's original queue, or to the busy main-agent reply path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SendDestination {
    Queue,
    BusyReply,
}

/// One ordinary send's persisted route decision, keyed by requestId: the
/// destination chosen once and the input's fingerprint. A retry with the
/// same id and content replays it; different content is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendRecord {
    pub request_id: String,
    pub fingerprint: String,
    pub destination: SendDestination,
}

/// One share's dedup record (task 16).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareReceiptRecord {
    pub request_id: String,
    pub fingerprint: String,
    pub task_id: String,
    /// The main-chat message id the shared conclusion was queued under.
    pub message_id: String,
}

/// One dispatch tool call's dedup record (task 28), keyed by `(request_id, action)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolReceiptRecord {
    pub request_id: String,
    pub action: String,
    pub fingerprint: String,
    pub task_id: String,
    pub outcome_phase: TaskPhase,
    pub outcome_revision: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination: Option<String>,
}

/// One send's dedup record: the payload fingerprint and the original
/// receipt, keyed by requestId. A retry with the same id and the same
/// fingerprint replays the receipt without a second change; a different
/// fingerprint is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReceiptRecord {
    pub request_id: String,
    pub fingerprint: String,
    pub task_id: String,
    pub input_id: String,
}

/// One root chat's task collection — the single writer of
/// `orchestration/<rootChatId>/`. Open one through
/// [`crate::agent::AgentRuntime::task_collection`], which validates the
/// root is a registered chat and caches the instance per root.
#[derive(Debug)]
pub struct TaskCollection {
    root_chat_id: String,
    dir: PathBuf,
    frame: Mutex<CollectionFrame>,
    /// Set when the owning root chat is being deleted (the delete fence,
    /// §3.6 pt 5): every write through any held Arc refuses from here on,
    /// so nothing a late caller or a winding-down run writes can recreate
    /// the records after the directory is removed.
    fenced: AtomicBool,
    /// The committed frame, published after every successful commit — the
    /// task-list watch reads it (current value first, then each change).
    /// `watch::Sender::send_replace` is sync and never blocks, so the
    /// critical section stays bounded.
    updates: watch::Sender<CollectionSnapshot>,
}

impl TaskCollection {
    /// Open (or prepare to create) the collection for a root chat. A
    /// missing directory is an empty collection; an unusable `state.json`
    /// refuses the collection and keeps the file.
    pub fn open(data_dir: &Path, root_chat_id: &str) -> Result<Self, StoreError> {
        let dir = collection_dir(data_dir, root_chat_id).ok_or_else(|| StoreError::PathUnsafe {
            kind: "root chat id",
            id: root_chat_id.to_string(),
        })?;
        let path = dir.join("state.json");
        let frame = match std::fs::read(&path) {
            // Only a fully written frame opens: `write_atomic` renames a
            // complete temp over the target, so a zero-byte file here is
            // outside damage, not a fresh collection — reading it as empty
            // would let the next commit overwrite what it lost.
            Ok(bytes) if bytes.is_empty() => {
                return Err(StoreError::Corrupt {
                    root: root_chat_id.to_string(),
                    reason: format!(
                        "{} is empty; a written frame is never zero bytes",
                        path.display()
                    ),
                });
            }
            Ok(bytes) => serde_json::from_slice::<CollectionFrame>(&bytes).map_err(|error| {
                StoreError::Corrupt {
                    root: root_chat_id.to_string(),
                    reason: format!("{} could not be parsed: {error}", path.display()),
                }
            })?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                CollectionFrame::default()
            }
            Err(error) => return Err(error.into()),
        };
        validate_frame(&frame, root_chat_id)?;
        let (updates, _) = watch::channel(CollectionSnapshot {
            version: frame.version,
            tasks: frame.tasks.clone(),
        });
        Ok(Self {
            root_chat_id: root_chat_id.to_string(),
            dir,
            frame: Mutex::new(frame),
            fenced: AtomicBool::new(false),
            updates,
        })
    }

    /// The root chat this collection belongs to.
    pub fn root_chat_id(&self) -> &str {
        &self.root_chat_id
    }

    /// Fence the collection: every write refuses from here on (§3.6 pt 5).
    /// Set by the root chat's delete path before the directory is removed;
    /// callers holding an Arc — a winding-down turn's absorb hook, a late
    /// delivery — get [`StoreError::Fenced`] instead of recreating files
    /// under a deleted root. Reads stay open.
    pub(crate) fn fence(&self) {
        self.fenced.store(true, Ordering::Release);
    }

    /// The write-path fence check. Reads are deliberately not checked: a
    /// fenced collection's records are still the truth about what existed.
    fn ensure_open(&self) -> Result<(), StoreError> {
        if self.fenced.load(Ordering::Acquire) {
            return Err(StoreError::Fenced(self.root_chat_id.clone()));
        }
        Ok(())
    }

    /// The current committed frame. Between a commit's atomic replace and
    /// nothing else this is exactly what `state.json` holds.
    pub fn snapshot(&self) -> CollectionSnapshot {
        let frame = self.frame.lock().unwrap_or_else(|error| error.into_inner());
        CollectionSnapshot {
            version: frame.version,
            tasks: frame.tasks.clone(),
        }
    }

    /// Watch the committed frame: the current snapshot first, then one
    /// snapshot per successful commit (the `WatchChatTasks` stream's
    /// collection half — the child records refresh off the chat's own
    /// transcript watch). A fenced or deleted collection keeps publishing
    /// its last committed frame to open receivers; the collection is gone,
    /// not lying about what existed.
    pub(crate) fn subscribe(&self) -> watch::Receiver<CollectionSnapshot> {
        self.updates.subscribe()
    }

    /// Create a task: the immutable starting background lands first (the
    /// large object), then the registration commits in the frame. A
    /// failure anywhere leaves no half task — at most an orphan background
    /// file, safe to clean up — and the existing frame byte-for-byte
    /// unchanged. The task id is engine-minted (a UUID); same-root
    /// references in the seed (`source`, `depends_on`) must already exist
    /// in this collection, so a forged cross-root reference is refused
    /// before anything is written.
    pub fn create_task(&self, seed: TaskSeed, background: &[u8]) -> Result<ChatTask, StoreError> {
        self.ensure_open()?;
        let task_id = uuid::Uuid::new_v4().to_string();
        // Fail fast on references that cannot be satisfied — before any
        // disk write — then re-validate inside the commit's critical
        // section, which is the authoritative check.
        {
            let frame = self.frame.lock().unwrap_or_else(|error| error.into_inner());
            validate_seed_refs(&frame, &seed)?;
            validate_seed_dependencies(&frame.tasks, &task_id, &seed)?;
        }
        let task_dir = self.task_dir(&task_id)?;
        write_atomic(&task_dir.join("background.json"), background)?;
        let task = ChatTask::new(self.root_chat_id.clone(), task_id, seed.clone());

        let mut frame = self.frame.lock().unwrap_or_else(|error| error.into_inner());
        validate_seed_refs(&frame, &seed)?;
        validate_seed_dependencies(&frame.tasks, &task.task_id, &seed)?;
        let previous = frame.clone();
        frame.tasks.push(task.clone());
        frame.version += 1;
        if let Err(error) = self.commit(&frame) {
            *frame = previous;
            return Err(error.into());
        }
        Ok(task)
    }

    /// The share a requestId already landed, when it did (task 16).
    pub fn share_receipt(&self, request_id: &str) -> Option<ShareReceiptRecord> {
        let frame = self.frame.lock().unwrap_or_else(|error| error.into_inner());
        frame
            .share_receipts
            .iter()
            .find(|record| record.request_id == request_id)
            .cloned()
    }

    /// Record a share's landing under its requestId (task 16). The same
    /// id with the same payload replays the original receipt; the same id
    /// with a different payload is refused — the original stands.
    pub fn record_share(
        &self,
        request_id: &str,
        fingerprint: &str,
        task_id: &str,
        message_id: &str,
    ) -> Result<ShareReceiptRecord, StoreError> {
        self.ensure_open()?;
        let mut frame = self.frame.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(record) = frame
            .share_receipts
            .iter()
            .find(|record| record.request_id == request_id)
        {
            if record.fingerprint == fingerprint {
                return Ok(record.clone());
            }
            return Err(StoreError::RequestConflict(request_id.to_string()));
        }
        if !frame.tasks.iter().any(|task| task.task_id == task_id) {
            return Err(StoreError::UnknownTask(task_id.to_string()));
        }
        let record = ShareReceiptRecord {
            request_id: request_id.to_string(),
            fingerprint: fingerprint.to_string(),
            task_id: task_id.to_string(),
            message_id: message_id.to_string(),
        };
        let previous = frame.clone();
        frame.share_receipts.push(record.clone());
        frame.version += 1;
        if let Err(error) = self.commit(&frame) {
            *frame = previous;
            return Err(error.into());
        }
        Ok(record)
    }

    /// The dispatch tool receipt for `(request_id, action)`, if already
    /// recorded (task 28). A read only; the frame stands.
    pub fn tool_receipt(&self, request_id: &str, action: &str) -> Option<ToolReceiptRecord> {
        let frame = self.frame.lock().unwrap_or_else(|error| error.into_inner());
        frame
            .tool_receipts
            .iter()
            .find(|record| record.request_id == request_id && record.action == action)
            .cloned()
    }

    /// Record a dispatch tool outcome under `(request_id, action)` (task 28).
    /// Replaying the same `(request_id, action)` and fingerprint returns the
    /// stored receipt without changing anything; changing parameters under the
    /// same key returns [`StoreError::RequestConflict`].
    pub fn record_tool_receipt(
        &self,
        record: ToolReceiptRecord,
    ) -> Result<ToolReceiptRecord, StoreError> {
        self.ensure_open()?;
        let mut frame = self.frame.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(existing) = frame
            .tool_receipts
            .iter()
            .find(|entry| entry.request_id == record.request_id && entry.action == record.action)
        {
            if existing.fingerprint == record.fingerprint {
                return Ok(existing.clone());
            }
            return Err(StoreError::RequestConflict(record.request_id));
        }
        if !frame
            .tasks
            .iter()
            .any(|task| task.task_id == record.task_id)
        {
            return Err(StoreError::UnknownTask(record.task_id));
        }
        let previous = frame.clone();
        frame.tool_receipts.push(record.clone());
        frame.version += 1;
        if let Err(error) = self.commit(&frame) {
            *frame = previous;
            return Err(error.into());
        }
        Ok(record)
    }

    /// The route record an ordinary send's requestId already chose, if it
    /// did (task 29). A read only; the frame stands.
    pub fn send_record(&self, request_id: &str) -> Option<SendRecord> {
        let frame = self.frame.lock().unwrap_or_else(|error| error.into_inner());
        frame
            .send_records
            .iter()
            .find(|record| record.request_id == request_id)
            .cloned()
    }

    /// Persist an ordinary send's destination under its requestId before
    /// the queue receives it (task 29). The same id with the same input
    /// fingerprint replays the stored record (the path chosen first stands
    /// whatever destination the caller computed now); different content is
    /// refused without changing anything.
    pub fn record_send(
        &self,
        request_id: &str,
        fingerprint: &str,
        destination: SendDestination,
    ) -> Result<SendRecord, StoreError> {
        self.ensure_open()?;
        let mut frame = self.frame.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(existing) = frame
            .send_records
            .iter()
            .find(|record| record.request_id == request_id)
        {
            if existing.fingerprint == fingerprint {
                return Ok(existing.clone());
            }
            return Err(StoreError::RequestConflict(request_id.to_string()));
        }
        let record = SendRecord {
            request_id: request_id.to_string(),
            fingerprint: fingerprint.to_string(),
            destination,
        };
        let previous = frame.clone();
        frame.send_records.push(record.clone());
        frame.version += 1;
        if let Err(error) = self.commit(&frame) {
            *frame = previous;
            return Err(error.into());
        }
        Ok(record)
    }

    /// The receipt a requestId was answered with, when it was — the
    /// request-level replay a task CREATE consults before minting
    /// anything: a retried create (same id, same first message) returns
    /// the task its first attempt minted instead of a second task. A read
    /// only; the frame stands.
    pub fn receipt(&self, request_id: &str) -> Option<ReceiptRecord> {
        let frame = self.frame.lock().unwrap_or_else(|error| error.into_inner());
        frame
            .receipts
            .iter()
            .find(|record| record.request_id == request_id)
            .cloned()
    }

    /// The task's immutable starting background, if it has one.
    pub fn task_background(&self, task_id: &str) -> Result<Option<Vec<u8>>, StoreError> {
        let path = self.task_dir(task_id)?.join("background.json");
        if !self.contains_task(task_id)? {
            return Err(StoreError::UnknownTask(task_id.to_string()));
        }
        match std::fs::read(&path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Deliver a supplement. The send is deduplicated by requestId: a
    /// retry with the same id and the same payload replays the original
    /// receipt and changes nothing (exactly one change per send) — the
    /// original receipt is the truth about where that send went, whatever
    /// task the retry names; the same id with different content is
    /// refused. The input is deduplicated by input id through the state
    /// machine, so a second requestId carrying an input the task already
    /// holds is refused too. Receipt and inbox entry commit in one atomic
    /// frame write.
    pub fn deliver_input(
        &self,
        request_id: &str,
        task_id: &str,
        input_id: &str,
        payload: &str,
    ) -> Result<DeliveryReceipt, StoreError> {
        self.ensure_open()?;
        let fingerprint = fingerprint(payload.as_bytes());
        let mut frame = self.frame.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(record) = frame
            .receipts
            .iter()
            .find(|record| record.request_id == request_id)
        {
            if record.fingerprint == fingerprint {
                return Ok(DeliveryReceipt {
                    task_id: record.task_id.clone(),
                    input_id: record.input_id.clone(),
                });
            }
            return Err(StoreError::RequestConflict(request_id.to_string()));
        }
        let task = frame
            .tasks
            .iter_mut()
            .find(|task| task.task_id == task_id)
            .ok_or_else(|| StoreError::UnknownTask(task_id.to_string()))?;
        task.apply(TaskAction::DeliverInput {
            input_id: input_id.to_string(),
        })?;
        let previous = frame.clone();
        frame.receipts.push(ReceiptRecord {
            request_id: request_id.to_string(),
            fingerprint,
            task_id: task_id.to_string(),
            input_id: input_id.to_string(),
        });
        frame.version += 1;
        if let Err(error) = self.commit(&frame) {
            *frame = previous;
            return Err(error.into());
        }
        Ok(DeliveryReceipt {
            task_id: task_id.to_string(),
            input_id: input_id.to_string(),
        })
    }

    /// Write one run's evidence (the large object — patches, command
    /// output, test results), then commit its reference into the frame.
    /// A failure leaves at most an orphan blob and no reference; the same
    /// (run, evidence) reference replayed changes nothing.
    pub fn write_evidence(
        &self,
        task_id: &str,
        run_id: &str,
        evidence_id: &str,
        bytes: &[u8],
    ) -> Result<EvidenceRef, StoreError> {
        self.ensure_open()?;
        // Path-safety first: every id that would build a storage path is
        // checked before the frame is even consulted.
        let task_dir = self.task_dir(task_id)?;
        if !id_is_path_safe(run_id) {
            return Err(StoreError::PathUnsafe {
                kind: "run id",
                id: run_id.to_string(),
            });
        }
        if !id_is_path_safe(evidence_id) {
            return Err(StoreError::PathUnsafe {
                kind: "evidence id",
                id: evidence_id.to_string(),
            });
        }
        // The task must be registered before anything lands under it.
        if !self.contains_task(task_id)? {
            return Err(StoreError::UnknownTask(task_id.to_string()));
        }
        let path = task_dir.join("evidence").join(run_id).join(evidence_id);
        write_atomic(&path, bytes)?;

        let mut frame = self.frame.lock().unwrap_or_else(|error| error.into_inner());
        let previous = frame.clone();
        let task = frame
            .tasks
            .iter_mut()
            .find(|task| task.task_id == task_id)
            .ok_or_else(|| StoreError::UnknownTask(task_id.to_string()))?;
        let reference = EvidenceRef {
            run_id: run_id.to_string(),
            evidence_id: evidence_id.to_string(),
        };
        if task.evidence_refs.contains(&reference) {
            return Ok(reference);
        }
        task.evidence_refs.push(reference.clone());
        frame.version += 1;
        if let Err(error) = self.commit(&frame) {
            *frame = previous;
            return Err(error.into());
        }
        Ok(reference)
    }

    /// One evidence blob by its reference, if it is on disk.
    pub fn task_evidence(
        &self,
        task_id: &str,
        run_id: &str,
        evidence_id: &str,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let task_dir = self.task_dir(task_id)?;
        for id in [("run id", run_id), ("evidence id", evidence_id)] {
            if !id_is_path_safe(id.1) {
                return Err(StoreError::PathUnsafe {
                    kind: id.0,
                    id: id.1.to_string(),
                });
            }
        }
        if !self.contains_task(task_id)? {
            return Err(StoreError::UnknownTask(task_id.to_string()));
        }
        match std::fs::read(task_dir.join("evidence").join(run_id).join(evidence_id)) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Land one supplement's payload (the user's text — the large object
    /// the state frame only references), before the inbox entry commits.
    /// A failure leaves an orphan file, never a half delivery; the same
    /// write replayed replaces the bytes with identical content.
    pub(crate) fn write_input_payload(
        &self,
        task_id: &str,
        input_id: &str,
        payload: &str,
    ) -> Result<(), StoreError> {
        self.ensure_open()?;
        write_atomic(
            &self.input_payload_path(task_id, input_id)?,
            payload.as_bytes(),
        )?;
        Ok(())
    }

    /// One supplement's payload text, if it is on disk.
    pub(crate) fn input_payload(
        &self,
        task_id: &str,
        input_id: &str,
    ) -> Result<Option<String>, StoreError> {
        match std::fs::read(self.input_payload_path(task_id, input_id)?) {
            Ok(bytes) => String::from_utf8(bytes)
                .map(Some)
                .map_err(|error| StoreError::Corrupt {
                    root: self.root_chat_id.clone(),
                    reason: format!("task {task_id} input {input_id} is not utf-8: {error}"),
                }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Best-effort removal of an orphaned payload — a delivery that
    /// replayed a receipt or hit a request conflict wrote bytes for an
    /// input the record never took. Safe to skip.
    pub(crate) fn remove_input_payload(&self, task_id: &str, input_id: &str) {
        if let Ok(path) = self.input_payload_path(task_id, input_id) {
            let _ = std::fs::remove_file(path);
        }
    }

    /// A supplement payload's path: `tasks/<taskId>/inputs/<inputId>.txt`.
    /// Both ids build the path, so both are checked first; the task must be
    /// registered before anything lands under it.
    fn input_payload_path(&self, task_id: &str, input_id: &str) -> Result<PathBuf, StoreError> {
        let task_dir = self.task_dir(task_id)?;
        if !id_is_path_safe(input_id) {
            return Err(StoreError::PathUnsafe {
                kind: "input id",
                id: input_id.to_string(),
            });
        }
        if !self.contains_task(task_id)? {
            return Err(StoreError::UnknownTask(task_id.to_string()));
        }
        Ok(task_dir.join("inputs").join(format!("{input_id}.txt")))
    }

    /// The task's own History file — the per-chat document format reused
    /// verbatim, at the same relative path a chat runtime writes it
    /// (`history/<taskId>.jsonl` inside the task's document directory), so
    /// the task run environment ([`crate::orchestration::runtime`]) and this
    /// store read and write ONE file.
    pub fn task_history_path(&self, task_id: &str) -> Result<PathBuf, StoreError> {
        Ok(self
            .task_dir(task_id)?
            .join("history")
            .join(format!("{task_id}.jsonl")))
    }

    /// The task's document directory — where its run environment's
    /// ChatRuntime lives (`background.json`, `history/`, `transcripts/`,
    /// `evidence/`). Path-safety refused first, like every path builder.
    pub(crate) fn task_dir_path(&self, task_id: &str) -> Result<PathBuf, StoreError> {
        self.task_dir(task_id)
    }

    /// The root's parallel limit once a user set it, else `None` (the
    /// default applies).
    pub fn parallel_runs(&self) -> Option<usize> {
        let frame = self.frame.lock().unwrap_or_else(|error| error.into_inner());
        frame.parallel_runs
    }

    /// Set the root's parallel limit (dynamic-orchestration §3.5: 可调
    /// 1–8). An out-of-range value is refused with nothing changed; an
    /// in-range one commits like every other write, so the limit survives
    /// a restart and stays this root's alone.
    pub fn set_parallel_runs(&self, runs: usize) -> Result<(), StoreError> {
        self.ensure_open()?;
        if !(1..=crate::subagents::MAX_RUNNING_CHILDREN).contains(&runs) {
            return Err(StoreError::InvalidParallelRuns {
                requested: runs,
                max: crate::subagents::MAX_RUNNING_CHILDREN,
            });
        }
        let mut frame = self.frame.lock().unwrap_or_else(|error| error.into_inner());
        if frame.parallel_runs == Some(runs) {
            return Ok(());
        }
        let previous = frame.clone();
        frame.parallel_runs = Some(runs);
        frame.version += 1;
        if let Err(error) = self.commit(&frame) {
            *frame = previous;
            return Err(error.into());
        }
        Ok(())
    }

    /// Archive or unarchive a record (task 15). Archiving is open only to
    /// a conversation that stopped with nothing undecided
    /// ([`ChatTask::is_archivable`]); it hides the record from the list
    /// and never deletes its history, stops nothing, and starts nothing.
    /// Unarchiving is always open. Both are interface toggles — the state
    /// machine never sees them.
    pub fn set_archived(&self, task_id: &str, archived: bool) -> Result<ChatTask, StoreError> {
        self.ensure_open()?;
        let mut frame = self.frame.lock().unwrap_or_else(|error| error.into_inner());
        let unchanged = {
            let task = frame
                .tasks
                .iter()
                .find(|task| task.task_id == task_id)
                .ok_or_else(|| StoreError::UnknownTask(task_id.to_string()))?;
            if archived && !task.is_archivable() {
                return Err(StoreError::NotArchivable {
                    task_id: task_id.to_string(),
                    reason: archive_refusal(task),
                });
            }
            task.archived == archived
        };
        let previous = frame.clone();
        if !unchanged {
            frame
                .tasks
                .iter_mut()
                .find(|task| task.task_id == task_id)
                .expect("checked above")
                .archived = archived;
            frame.version += 1;
            if let Err(error) = self.commit(&frame) {
                *frame = previous;
                return Err(error.into());
            }
        }
        Ok(frame
            .tasks
            .iter()
            .find(|task| task.task_id == task_id)
            .cloned()
            .expect("checked above"))
    }

    /// Advance the user's read cursor to `event_id` (task 15). Only the
    /// task's CURRENT event can be read: an id from an older frame is a
    /// stale view, and the newer event it never saw stays unread. A read
    /// of the cursor already held changes nothing.
    pub fn mark_read(&self, task_id: &str, event_id: &str) -> Result<ChatTask, StoreError> {
        self.ensure_open()?;
        let mut frame = self.frame.lock().unwrap_or_else(|error| error.into_inner());
        let unchanged = {
            let task = frame
                .tasks
                .iter()
                .find(|task| task.task_id == task_id)
                .ok_or_else(|| StoreError::UnknownTask(task_id.to_string()))?;
            task.read_cursor.as_deref() == Some(event_id)
                || task.event.as_ref().map(|event| event.id.as_str()) != Some(event_id)
        };
        let previous = frame.clone();
        if !unchanged {
            frame
                .tasks
                .iter_mut()
                .find(|task| task.task_id == task_id)
                .expect("checked above")
                .read_cursor = Some(event_id.to_string());
            frame.version += 1;
            if let Err(error) = self.commit(&frame) {
                *frame = previous;
                return Err(error.into());
            }
        }
        Ok(frame
            .tasks
            .iter()
            .find(|task| task.task_id == task_id)
            .cloned()
            .expect("checked above"))
    }

    /// Apply one state-machine action to a task and commit it atomically —
    /// the record write the driver's run boundaries go through (queue,
    /// begin, settle, stop). The frame lock is the whole critical section:
    /// validate against the live frame, apply, commit, roll the in-memory
    /// frame back on a failed commit. The caller owns any RPC-level target
    /// revision check ([`crate::orchestration::model`] — only a review
    /// verdict carries its own revision binding).
    ///
    /// A transition into a state worth the user's attention mints the
    /// task's next stable event here (task 15) — inside the same commit,
    /// so the event and the phase it reports never land apart.
    pub(crate) fn apply_task_action(
        &self,
        task_id: &str,
        action: TaskAction,
    ) -> Result<ChatTask, StoreError> {
        self.ensure_open()?;
        let mut frame = self.frame.lock().unwrap_or_else(|error| error.into_inner());
        let previous = frame.clone();
        let applied = {
            let task = frame
                .tasks
                .iter_mut()
                .find(|task| task.task_id == task_id)
                .ok_or_else(|| StoreError::UnknownTask(task_id.to_string()))?;
            let before = event_fingerprint(task);
            task.apply(action)?;
            record_event(task, before);
            task.clone()
        };
        frame.version += 1;
        if let Err(error) = self.commit(&frame) {
            *frame = previous;
            return Err(error.into());
        }
        Ok(applied)
    }

    /// Append one completed message to a task's History. The single writer
    /// is the task's run — at most one executor writes a task's History at
    /// a time (tech design §3.2); the collection lock guards the state
    /// frame, not this document. Only a registered task's History can be
    /// written: registration gates execution, so an orphan directory
    /// cannot grow a conversation.
    pub fn append_task_history(
        &self,
        task_id: &str,
        message: &AgentMessage,
    ) -> Result<(), StoreError> {
        self.ensure_open()?;
        let path = self.task_history_path(task_id)?;
        if !self.contains_task(task_id)? {
            return Err(StoreError::UnknownTask(task_id.to_string()));
        }
        history::append_entry_at(&path, &HistoryEntry::Message(message.clone()))?;
        Ok(())
    }

    /// Replay a task's History. A task that never ran replays empty; a
    /// damaged History surfaces as [`StoreError::Corrupt`] naming the file.
    pub fn task_history(&self, task_id: &str) -> Result<Vec<AgentMessage>, StoreError> {
        let path = self.task_history_path(task_id)?;
        if !self.contains_task(task_id)? {
            return Err(StoreError::UnknownTask(task_id.to_string()));
        }
        history::replay_at(&path)
            .map(|replayed| replayed.messages)
            .map_err(|reason| StoreError::Corrupt {
                root: self.root_chat_id.clone(),
                reason,
            })
    }

    /// The main timeline's metadata index, in commit (intake) order — no
    /// bodies, safe to publish in every `WatchChatTasks` frame.
    pub fn timeline_index(&self) -> Vec<TimelineIndexEntry> {
        let frame = self.frame.lock().unwrap_or_else(|error| error.into_inner());
        frame.timeline.clone()
    }

    /// One timeline record's full body by stable id, when this root holds it.
    pub fn timeline_record(&self, id: &str) -> Result<Option<TimelineRecord>, StoreError> {
        if !id_is_path_safe(id) {
            return Err(StoreError::PathUnsafe {
                kind: "timeline record id",
                id: id.to_string(),
            });
        }
        let present = {
            let frame = self.frame.lock().unwrap_or_else(|error| error.into_inner());
            frame.timeline.iter().any(|entry| entry.id == id)
        };
        if !present {
            return Ok(None);
        }
        let path = self.dir.join("timeline").join(format!("{id}.json"));
        match std::fs::read(&path) {
            Ok(bytes) => {
                serde_json::from_slice(&bytes)
                    .map(Some)
                    .map_err(|error| StoreError::Corrupt {
                        root: self.root_chat_id.clone(),
                        reason: format!("timeline record {id} could not be parsed: {error}"),
                    })
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Every timeline record body, ordered by committed seq. Fails instead of
    /// silently skipping a corrupt, unreadable, or missing body so callers
    /// advancing `timeline_cursor` never jump over a record.
    pub(crate) fn try_timeline_records(&self) -> Result<Vec<TimelineRecord>, StoreError> {
        let ids: Vec<String> = self
            .timeline_index()
            .into_iter()
            .map(|entry| entry.id)
            .collect();
        let mut records = Vec::with_capacity(ids.len());
        for id in &ids {
            match self.timeline_record(id)? {
                Some(record) => records.push(record),
                None => {
                    return Err(StoreError::Corrupt {
                        root: self.root_chat_id.clone(),
                        reason: format!("timeline record {id} body is missing"),
                    });
                }
            }
        }
        records.sort_by_key(|record| record.seq);
        Ok(records)
    }

    /// Every timeline record body, ordered by committed seq.
    pub fn timeline_records(&self) -> Vec<TimelineRecord> {
        let ids: Vec<String> = self
            .timeline_index()
            .into_iter()
            .map(|entry| entry.id)
            .collect();
        let mut records: Vec<TimelineRecord> = ids
            .iter()
            .filter_map(|id| self.timeline_record(id).ok().flatten())
            .collect();
        records.sort_by_key(|record| record.seq);
        records
    }

    /// The highest seq the main History consumed; 0 before anything.
    pub fn timeline_cursor(&self) -> u64 {
        let frame = self.frame.lock().unwrap_or_else(|error| error.into_inner());
        frame.timeline_cursor
    }

    /// Advance the main timeline consumption cursor monotonically. A stale
    /// lower cursor is a no-op; the cursor never moves backwards.
    pub fn advance_timeline_cursor(&self, up_to: u64) -> Result<u64, StoreError> {
        self.ensure_open()?;
        let mut frame = self.frame.lock().unwrap_or_else(|error| error.into_inner());
        if up_to <= frame.timeline_cursor {
            return Ok(frame.timeline_cursor);
        }
        let previous = frame.clone();
        frame.timeline_cursor = up_to;
        frame.version += 1;
        if let Err(error) = self.commit_frame_only(&frame) {
            *frame = previous;
            return Err(error.into());
        }
        Ok(frame.timeline_cursor)
    }

    /// Begin (or return) a timeline record under a stable id. A repeated
    /// id returns the existing record and changes nothing — retries and
    /// duplicate sends never mint a second row. The body lands first, the
    /// index reference commits after it.
    pub(crate) fn begin_timeline_record(
        &self,
        new: NewTimelineRecord,
    ) -> Result<TimelineRecord, StoreError> {
        self.ensure_open()?;
        if !id_is_path_safe(&new.id) {
            return Err(StoreError::PathUnsafe {
                kind: "timeline record id",
                id: new.id,
            });
        }
        let mut frame = self.frame.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(existing) = frame.timeline.iter().find(|entry| entry.id == new.id) {
            let seq = existing.seq;
            drop(frame);
            return self
                .timeline_record(&new.id)?
                .ok_or_else(|| StoreError::Corrupt {
                    root: self.root_chat_id.clone(),
                    reason: format!("timeline {} is indexed without its body", new.id),
                })
                .map(|mut record| {
                    record.seq = seq;
                    record
                });
        }
        let seq = frame
            .timeline
            .iter()
            .map(|entry| entry.seq)
            .max()
            .unwrap_or(0)
            + 1;
        let record = TimelineRecord {
            id: new.id.clone(),
            seq,
            kind: new.kind,
            status: TimelineRecordStatus::Pending,
            request_id: new.request_id,
            task_id: new.task_id,
            report_id: new.report_id,
            prompt: new.prompt,
            answer: None,
            error: None,
            actions: Vec::new(),
            unmet: Vec::new(),
            limits: Vec::new(),
            error_kind: None,
            request: new.request,
            supersedes: new.supersedes,
            retry_of: new.retry_of,
            at: new.at,
            visible: new.visible,
        };
        let body = serde_json::to_vec_pretty(&record)
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        write_atomic(
            &self.dir.join("timeline").join(format!("{}.json", new.id)),
            &body,
        )?;
        let previous = frame.clone();
        frame.timeline.push(TimelineIndexEntry::from(&record));
        frame.version += 1;
        if let Err(error) = self.commit(&frame) {
            *frame = previous;
            let _ =
                std::fs::remove_file(self.dir.join("timeline").join(format!("{}.json", new.id)));
            return Err(error.into());
        }
        Ok(record)
    }

    /// Update one timeline record's body and its index metadata in one
    /// commit. Missing records are unknown, never silently created. If
    /// `requeue_past_cursor` is true and the record's seq was already passed
    /// by `timeline_cursor`, it moves to `max_seq + 1` so a retried busy
    /// reply that settles later is absorbed again.
    pub fn update_timeline_record(
        &self,
        id: &str,
        update: impl FnOnce(&mut TimelineRecord),
    ) -> Result<TimelineRecord, StoreError> {
        self.update_timeline_record_with_requeue(id, false, update)
    }

    pub(crate) fn update_timeline_record_with_requeue(
        &self,
        id: &str,
        requeue_past_cursor: bool,
        update: impl FnOnce(&mut TimelineRecord),
    ) -> Result<TimelineRecord, StoreError> {
        self.ensure_open()?;
        if !id_is_path_safe(id) {
            return Err(StoreError::PathUnsafe {
                kind: "timeline record id",
                id: id.to_string(),
            });
        }
        let mut frame = self.frame.lock().unwrap_or_else(|error| error.into_inner());
        let index = frame
            .timeline
            .iter()
            .position(|entry| entry.id == id)
            .ok_or_else(|| StoreError::UnknownTimeline(id.to_owned()))?;
        let path = self.dir.join("timeline").join(format!("{id}.json"));
        let mut record: TimelineRecord = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| StoreError::Corrupt {
                root: self.root_chat_id.clone(),
                reason: format!("timeline record {id} could not be parsed: {error}"),
            })?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(StoreError::UnknownTimeline(id.to_string()));
            }
            Err(error) => return Err(error.into()),
        };
        let before = record.clone();
        update(&mut record);
        if requeue_past_cursor && record.seq <= frame.timeline_cursor {
            record.seq = frame
                .timeline
                .iter()
                .map(|entry| entry.seq)
                .max()
                .unwrap_or(0)
                + 1;
        }
        let entry = TimelineIndexEntry::from(&record);
        if record == before && frame.timeline[index] == entry {
            return Ok(record);
        }
        let body = serde_json::to_vec_pretty(&record)
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        write_atomic(&path, &body)?;
        let previous = frame.clone();
        frame.timeline[index] = entry;
        frame.version += 1;
        if let Err(error) = self.commit(&frame) {
            *frame = previous;
            let _ = write_atomic(
                &path,
                &serde_json::to_vec_pretty(&before).unwrap_or_default(),
            );
            return Err(error.into());
        }
        Ok(record)
    }

    /// The latest timeline record for a requestId (and optional kind).
    pub fn timeline_for_request(
        &self,
        request_id: &str,
        kind: Option<TimelineRecordKind>,
    ) -> Option<TimelineRecord> {
        let id = {
            let frame = self.frame.lock().unwrap_or_else(|error| error.into_inner());
            frame
                .timeline
                .iter()
                .rev()
                .find(|entry| {
                    entry.request_id.as_deref() == Some(request_id)
                        && kind.is_none_or(|wanted| entry.kind == wanted)
                })
                .map(|entry| entry.id.clone())
        }?;
        self.timeline_record(&id).ok().flatten()
    }

    /// Write a report's body file (the large object) before its reference
    /// commits. A retry overwrites the same stable reportId with identical
    /// or newer content; the index commit is what publishes it.
    pub(crate) fn write_report_body(&self, report: &TaskReportRecord) -> Result<(), StoreError> {
        self.ensure_open()?;
        if !id_is_path_safe(&report.report_id) {
            return Err(StoreError::PathUnsafe {
                kind: "report id",
                id: report.report_id.clone(),
            });
        }
        let bytes = serde_json::to_vec_pretty(report)
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        write_atomic(
            &self
                .dir
                .join("reports")
                .join(format!("{}.json", report.report_id)),
            &bytes,
        )?;
        Ok(())
    }

    /// One stored report by stable id, when this root published it.
    pub fn report(&self, report_id: &str) -> Result<Option<TaskReportFields>, StoreError> {
        if !id_is_path_safe(report_id) {
            return Err(StoreError::PathUnsafe {
                kind: "report id",
                id: report_id.to_string(),
            });
        }
        let indexed = {
            let frame = self.frame.lock().unwrap_or_else(|error| error.into_inner());
            frame
                .report_index
                .iter()
                .any(|entry| entry.report_id == report_id)
        };
        if !indexed {
            return Ok(None);
        }
        let path = self.dir.join("reports").join(format!("{report_id}.json"));
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let record: TaskReportRecord =
            serde_json::from_slice(&bytes).map_err(|error| StoreError::Corrupt {
                root: self.root_chat_id.clone(),
                reason: format!("report {report_id} could not be parsed: {error}"),
            })?;
        if record.root_chat_id != self.root_chat_id {
            return Err(StoreError::Corrupt {
                root: self.root_chat_id.clone(),
                reason: format!(
                    "report {report_id} names root {:?}, not this collection's root",
                    record.root_chat_id
                ),
            });
        }
        Ok(Some(TaskReportFields {
            report_id: record.report_id,
            task_id: (!record.task_id.is_empty()).then_some(record.task_id),
            task_title: (!record.task_title.is_empty()).then_some(record.task_title),
            revision: record.revision,
            run_id: record.run_id,
            verdict: record.verdict,
            effect: record.effect,
            verification: record.verification,
            unmet: record.unmet,
            limits: record.limits,
            evidence_refs: record.evidence_refs,
            usage: record.usage,
            overall_items: record.overall_items,
            at: record.at,
        }))
    }

    /// Stored reports for one task, newest first (review input reads prior
    /// failures and setup, overall checks use the latest per task).
    pub fn reports_for_task(&self, task_id: &str) -> Vec<TaskReportRecord> {
        let ids: Vec<String> = {
            let frame = self.frame.lock().unwrap_or_else(|error| error.into_inner());
            frame
                .report_index
                .iter()
                .filter(|entry| entry.task_id.as_deref() == Some(task_id))
                .map(|entry| entry.report_id.clone())
                .collect()
        };
        let mut reports: Vec<TaskReportRecord> = ids
            .iter()
            .filter_map(|id| {
                std::fs::read(self.dir.join("reports").join(format!("{id}.json")))
                    .ok()
                    .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            })
            .collect();
        reports.sort_by_key(|report| std::cmp::Reverse(report.at));
        reports
    }

    /// Rebuild any report's main-timeline projection that a crash between
    /// its two writes could leave committed in the report index but absent
    /// from the timeline (task 37: 重启补齐已提交但未发布的项). Idempotent:
    /// every already-published report is untouched.
    pub(crate) fn repair_report_timelines(&self) -> Result<(), StoreError> {
        self.ensure_open()?;
        let mut frame = self.frame.lock().unwrap_or_else(|error| error.into_inner());
        let missing: Vec<ReportIndexEntry> = frame
            .report_index
            .iter()
            .filter(|entry| {
                !frame
                    .timeline
                    .iter()
                    .any(|timeline| timeline.id == entry.timeline_id)
            })
            .cloned()
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let previous = frame.clone();
        let mut next_seq = frame
            .timeline
            .iter()
            .map(|entry| entry.seq)
            .max()
            .unwrap_or(0)
            + 1;
        for entry in missing {
            if !id_is_path_safe(&entry.timeline_id) {
                return Err(StoreError::PathUnsafe {
                    kind: "timeline record id",
                    id: entry.timeline_id.clone(),
                });
            }
            let path = self
                .dir
                .join("reports")
                .join(format!("{}.json", entry.report_id));
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            let Ok(report) = serde_json::from_slice::<TaskReportRecord>(&bytes) else {
                continue;
            };
            if report.root_chat_id != self.root_chat_id {
                return Err(StoreError::Corrupt {
                    root: self.root_chat_id.clone(),
                    reason: format!(
                        "report {} names root {:?}, not this collection's root",
                        report.report_id, report.root_chat_id
                    ),
                });
            }
            let kind = if report.task_id.is_empty() {
                TimelineRecordKind::OverallCheck
            } else {
                TimelineRecordKind::TaskReport
            };
            let record = TimelineRecord {
                id: entry.timeline_id.clone(),
                seq: next_seq,
                kind,
                status: TimelineRecordStatus::Completed,
                request_id: None,
                task_id: (!report.task_id.is_empty()).then(|| report.task_id.clone()),
                report_id: Some(report.report_id.clone()),
                prompt: None,
                answer: Some(report.effect.clone()),
                error: None,
                actions: Vec::new(),
                unmet: report.unmet.clone(),
                limits: report.limits.clone(),
                error_kind: None,
                request: None,
                supersedes: None,
                retry_of: None,
                at: report.at,
                visible: true,
            };
            let body = serde_json::to_vec_pretty(&record)
                .map_err(|error| std::io::Error::other(error.to_string()))?;
            write_atomic(
                &self
                    .dir
                    .join("timeline")
                    .join(format!("{}.json", record.id)),
                &body,
            )?;
            frame.timeline.push(TimelineIndexEntry::from(&record));
            next_seq += 1;
        }
        if frame.timeline.len() == previous.timeline.len() {
            return Ok(());
        }
        frame.version += 1;
        if let Err(error) = self.commit(&frame) {
            *frame = previous;
            return Err(error.into());
        }
        Ok(())
    }

    /// Publish a standalone report (an overall check, task 38) with its
    /// timeline index entry in one frame commit. Replaying the same stable
    /// report id updates the existing row rather than duplicating it.
    pub(crate) fn publish_report(
        &self,
        report: &TaskReportRecord,
        timeline: NewTimelineRecord,
    ) -> Result<TimelineRecord, StoreError> {
        self.ensure_open()?;
        if report.root_chat_id != self.root_chat_id {
            return Err(StoreError::Corrupt {
                root: self.root_chat_id.clone(),
                reason: format!(
                    "report {} names root {:?}, not this collection's root",
                    report.report_id, report.root_chat_id
                ),
            });
        }
        if !id_is_path_safe(&report.report_id) || !id_is_path_safe(&timeline.id) {
            return Err(StoreError::PathUnsafe {
                kind: "report id",
                id: report.report_id.clone(),
            });
        }
        let mut frame = self.frame.lock().unwrap_or_else(|error| error.into_inner());
        let previous = frame.clone();
        let existing_seq = frame
            .timeline
            .iter()
            .find(|entry| entry.id == timeline.id)
            .map(|entry| entry.seq);
        let seq = existing_seq.unwrap_or_else(|| {
            frame
                .timeline
                .iter()
                .map(|entry| entry.seq)
                .max()
                .unwrap_or(0)
                + 1
        });
        let record = TimelineRecord {
            id: timeline.id.clone(),
            seq,
            kind: timeline.kind,
            status: TimelineRecordStatus::Completed,
            request_id: timeline.request_id,
            task_id: timeline.task_id,
            report_id: timeline.report_id,
            prompt: timeline.prompt,
            answer: Some(report.effect.clone()),
            error: None,
            actions: Vec::new(),
            unmet: report.unmet.clone(),
            limits: report.limits.clone(),
            error_kind: None,
            request: timeline.request,
            supersedes: timeline.supersedes,
            retry_of: timeline.retry_of,
            at: timeline.at,
            visible: timeline.visible,
        };
        let report_path = self
            .dir
            .join("reports")
            .join(format!("{}.json", report.report_id));
        let timeline_path = self
            .dir
            .join("timeline")
            .join(format!("{}.json", timeline.id));
        let previous_report = snapshot_file(&report_path);
        let previous_timeline = snapshot_file(&timeline_path);
        self.write_report_body(report)?;
        let timeline_bytes = serde_json::to_vec_pretty(&record)
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        if let Err(error) = write_atomic(&timeline_path, &timeline_bytes) {
            restore_file(&report_path, previous_report);
            return Err(error.into());
        }
        let report_index_entry = ReportIndexEntry {
            report_id: report.report_id.clone(),
            task_id: (!report.task_id.is_empty()).then(|| report.task_id.clone()),
            revision: report.revision,
            run_id: report.run_id.clone(),
            verdict: report.verdict,
            timeline_id: record.id.clone(),
            at: report.at,
        };
        if let Some(entry) = frame
            .report_index
            .iter_mut()
            .find(|entry| entry.report_id == report.report_id)
        {
            *entry = report_index_entry;
        } else {
            frame.report_index.push(report_index_entry);
        }
        if let Some(entry) = frame
            .timeline
            .iter_mut()
            .find(|entry| entry.id == record.id)
        {
            *entry = TimelineIndexEntry::from(&record);
        } else {
            frame.timeline.push(TimelineIndexEntry::from(&record));
        }
        frame.version += 1;
        if let Err(error) = self.commit(&frame) {
            *frame = previous;
            restore_file(&report_path, previous_report);
            restore_file(&timeline_path, previous_timeline);
            return Err(error.into());
        }
        Ok(record)
    }

    /// Atomically commit an optional rework defect note (payload, receipt,
    /// inbox entry), the review state transition (guarded by `expected_run_id`
    /// when supplied), the report body, and the timeline record under one
    /// frame lock. Any failure rolls back the in-memory frame and restores or
    /// removes every file touched.
    pub(crate) fn apply_task_action_with_report_and_rework(
        &self,
        task_id: &str,
        action: TaskAction,
        report: &TaskReportRecord,
        timeline: NewTimelineRecord,
        expected_run_id: Option<&str>,
        rework: Option<PendingRework<'_>>,
    ) -> Result<(ChatTask, TimelineRecord, TimelineRecord), StoreError> {
        self.ensure_open()?;
        if report.root_chat_id != self.root_chat_id {
            return Err(StoreError::Corrupt {
                root: self.root_chat_id.clone(),
                reason: format!(
                    "report {} names root {:?}, not this collection's root",
                    report.report_id, report.root_chat_id
                ),
            });
        }
        if !id_is_path_safe(&report.report_id) || !id_is_path_safe(&timeline.id) {
            return Err(StoreError::PathUnsafe {
                kind: "report id",
                id: report.report_id.clone(),
            });
        }
        if let Some(ref rework) = rework
            && !id_is_path_safe(rework.input_id)
        {
            return Err(StoreError::PathUnsafe {
                kind: "input id",
                id: rework.input_id.to_string(),
            });
        }
        let mut frame = self.frame.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(expected_run_id) = expected_run_id {
            let task = frame
                .tasks
                .iter()
                .find(|task| task.task_id == task_id)
                .ok_or_else(|| StoreError::UnknownTask(task_id.to_string()))?;
            if task.run_id.as_deref() != Some(expected_run_id) {
                return Err(TransitionError::UnknownRun {
                    run_id: expected_run_id.to_string(),
                }
                .into());
            }
        }
        let previous = frame.clone();
        let mut input_backup: Option<(PathBuf, Option<Vec<u8>>)> = None;
        if let Some(rework) = rework {
            let input_fingerprint = fingerprint(rework.payload.as_bytes());
            let already_receipted = match frame
                .receipts
                .iter()
                .find(|record| record.request_id == rework.request_id)
            {
                Some(existing) if existing.fingerprint == input_fingerprint => true,
                Some(_) => {
                    return Err(StoreError::RequestConflict(rework.request_id.to_string()));
                }
                None => false,
            };
            if !already_receipted {
                let task = frame
                    .tasks
                    .iter_mut()
                    .find(|task| task.task_id == task_id)
                    .ok_or_else(|| StoreError::UnknownTask(task_id.to_string()))?;
                task.apply(TaskAction::DeliverInput {
                    input_id: rework.input_id.to_string(),
                })
                .map_err(|error| {
                    *frame = previous.clone();
                    StoreError::from(error)
                })?;
                frame.receipts.push(ReceiptRecord {
                    request_id: rework.request_id.to_string(),
                    fingerprint: input_fingerprint,
                    task_id: task_id.to_string(),
                    input_id: rework.input_id.to_string(),
                });
                let input_path = self
                    .dir
                    .join("tasks")
                    .join(task_id)
                    .join("inputs")
                    .join(format!("{}.txt", rework.input_id));
                let prior = snapshot_file(&input_path);
                if let Err(error) = write_atomic(&input_path, rework.payload.as_bytes()) {
                    *frame = previous;
                    return Err(error.into());
                }
                input_backup = Some((input_path, prior));
            }
        }
        let applied = {
            let task = match frame.tasks.iter_mut().find(|task| task.task_id == task_id) {
                Some(task) => task,
                None => {
                    *frame = previous;
                    if let Some((path, prior)) = input_backup {
                        restore_file(&path, prior);
                    }
                    return Err(StoreError::UnknownTask(task_id.to_string()));
                }
            };
            let before = event_fingerprint(task);
            if let Err(error) = task.apply(action) {
                *frame = previous;
                if let Some((path, prior)) = input_backup {
                    restore_file(&path, prior);
                }
                return Err(error.into());
            }
            record_event(task, before);
            task.clone()
        };
        // Existing timeline record (e.g. a report updated under its stable
        // id) or a fresh one with the next seq.
        let existing_seq = frame
            .timeline
            .iter()
            .find(|entry| entry.id == timeline.id)
            .map(|entry| entry.seq);
        let report_path = self
            .dir
            .join("reports")
            .join(format!("{}.json", report.report_id));
        let timeline_path = self
            .dir
            .join("timeline")
            .join(format!("{}.json", timeline.id));
        let previous_report = snapshot_file(&report_path);
        let previous_timeline = snapshot_file(&timeline_path);
        let (timeline_record, timeline_record_for_task) = {
            let seq = existing_seq.unwrap_or_else(|| {
                frame
                    .timeline
                    .iter()
                    .map(|entry| entry.seq)
                    .max()
                    .unwrap_or(0)
                    + 1
            });
            let existing = existing_seq.and_then(|_| {
                std::fs::read(&timeline_path)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<TimelineRecord>(&bytes).ok())
            });
            let record = match existing {
                Some(mut record) => {
                    record.kind = timeline.kind;
                    record.status = TimelineRecordStatus::Completed;
                    record.task_id = timeline.task_id.clone();
                    record.report_id = timeline.report_id.clone();
                    record.answer = Some(report.effect.clone());
                    record.unmet = report.unmet.clone();
                    record.limits = report.limits.clone();
                    record.at = timeline.at;
                    record.visible = timeline.visible;
                    record
                }
                None => TimelineRecord {
                    id: timeline.id.clone(),
                    seq,
                    kind: timeline.kind,
                    status: TimelineRecordStatus::Completed,
                    request_id: timeline.request_id,
                    task_id: timeline.task_id,
                    report_id: timeline.report_id,
                    prompt: timeline.prompt,
                    answer: Some(report.effect.clone()),
                    error: None,
                    actions: Vec::new(),
                    unmet: report.unmet.clone(),
                    limits: report.limits.clone(),
                    error_kind: None,
                    request: timeline.request,
                    supersedes: timeline.supersedes,
                    retry_of: timeline.retry_of,
                    at: timeline.at,
                    visible: timeline.visible,
                },
            };
            // Bodies first: report and timeline JSON land before the Frame
            // commit references them.
            if let Err(error) = self.write_report_body(report) {
                *frame = previous;
                if let Some((path, prior)) = input_backup {
                    restore_file(&path, prior);
                }
                return Err(error);
            }
            let timeline_bytes = match serde_json::to_vec_pretty(&record) {
                Ok(bytes) => bytes,
                Err(error) => {
                    *frame = previous;
                    restore_file(&report_path, previous_report);
                    if let Some((path, prior)) = input_backup {
                        restore_file(&path, prior);
                    }
                    return Err(StoreError::Io(std::io::Error::other(error.to_string())));
                }
            };
            if let Err(error) = write_atomic(&timeline_path, &timeline_bytes) {
                *frame = previous;
                restore_file(&report_path, previous_report);
                if let Some((path, prior)) = input_backup {
                    restore_file(&path, prior);
                }
                return Err(error.into());
            }
            (record.clone(), record)
        };
        let report_index_entry = ReportIndexEntry {
            report_id: report.report_id.clone(),
            task_id: (!report.task_id.is_empty()).then(|| report.task_id.clone()),
            revision: report.revision,
            run_id: report.run_id.clone(),
            verdict: report.verdict,
            timeline_id: timeline_record.id.clone(),
            at: report.at,
        };
        if let Some(entry) = frame
            .report_index
            .iter_mut()
            .find(|entry| entry.report_id == report.report_id)
        {
            *entry = report_index_entry;
        } else {
            frame.report_index.push(report_index_entry);
        }
        if let Some(entry) = frame
            .timeline
            .iter_mut()
            .find(|entry| entry.id == timeline_record.id)
        {
            *entry = TimelineIndexEntry::from(&timeline_record);
        } else {
            frame
                .timeline
                .push(TimelineIndexEntry::from(&timeline_record));
        }
        frame.version += 1;
        if let Err(error) = self.commit(&frame) {
            *frame = previous;
            restore_file(&report_path, previous_report);
            restore_file(&timeline_path, previous_timeline);
            if let Some((path, prior)) = input_backup {
                restore_file(&path, prior);
            }
            return Err(error.into());
        }
        Ok((applied, timeline_record, timeline_record_for_task))
    }

    /// Commit a frame without republishing the task-only snapshot? The
    /// timeline cursor is main-chat state the task-list watch must see, so
    /// every commit publishes the task snapshot as usual through `commit`.
    fn commit_frame_only(&self, frame: &CollectionFrame) -> std::io::Result<()> {
        self.commit(frame)
    }

    /// Commit the frame atomically and durably: serialize, temp file,
    /// sync, atomic replace, directory flush — then publish the snapshot.
    /// The publish is the commit's last step, so a woken reader never sees
    /// a version the disk does not hold.
    fn commit(&self, frame: &CollectionFrame) -> std::io::Result<()> {
        let bytes = serde_json::to_vec_pretty(frame)
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        write_atomic(&self.dir.join("state.json"), &bytes)?;
        self.updates.send_replace(CollectionSnapshot {
            version: frame.version,
            tasks: frame.tasks.clone(),
        });
        Ok(())
    }

    fn contains_task(&self, task_id: &str) -> Result<bool, StoreError> {
        let frame = self.frame.lock().unwrap_or_else(|error| error.into_inner());
        Ok(frame.tasks.iter().any(|task| task.task_id == task_id))
    }

    /// A task's document directory, refused for any id that would not stay
    /// inside it.
    fn task_dir(&self, task_id: &str) -> Result<PathBuf, StoreError> {
        if !id_is_path_safe(task_id) {
            return Err(StoreError::PathUnsafe {
                kind: "task id",
                id: task_id.to_string(),
            });
        }
        Ok(self.dir.join("tasks").join(task_id))
    }
}

/// What about a record an event reports: the phase, the wait, and the run
/// an outcome names. Two records with the same fingerprint are the same
/// news; a transition that changes it into a notable state mints an event.
fn event_fingerprint(task: &ChatTask) -> (TaskPhase, Option<TaskWaitReason>, Option<String>) {
    (
        task.phase,
        task.waiting_for.clone(),
        task.outcome
            .as_ref()
            .and_then(|outcome| outcome.run_id().map(str::to_owned)),
    )
}

/// The event a record's CURRENT state is worth — `None` for the states the
/// user need not be reminded of (work in flight, a wait the system lifts
/// on its own: a slot, a prerequisite, a file lock).
fn notable_event(task: &ChatTask) -> Option<TaskEventKind> {
    match task.phase {
        TaskPhase::Idle => Some(TaskEventKind::Answered),
        TaskPhase::PendingCheck => Some(TaskEventKind::AwaitingCheck),
        TaskPhase::Failed => Some(TaskEventKind::Failed),
        TaskPhase::Interrupted => Some(TaskEventKind::Interrupted),
        TaskPhase::Stopped => Some(TaskEventKind::Stopped),
        TaskPhase::Passed => Some(TaskEventKind::Passed),
        TaskPhase::Waiting => match task.waiting_for.as_ref() {
            Some(TaskWaitReason::Approval) => Some(TaskEventKind::Approval),
            Some(TaskWaitReason::Question { .. }) => Some(TaskEventKind::Question),
            Some(TaskWaitReason::Conflict) => Some(TaskEventKind::Conflict),
            Some(TaskWaitReason::User) => Some(TaskEventKind::Decision),
            Some(
                TaskWaitReason::Slot
                | TaskWaitReason::Prerequisite { .. }
                | TaskWaitReason::File { .. },
            )
            | None => None,
        },
        TaskPhase::Running | TaskPhase::Stopping | TaskPhase::Reworking | TaskPhase::Reviewing => {
            None
        }
    }
}

/// Mint the task's next stable event when the transition moved it into a
/// notable state it was not already reporting. The id embeds the per-task
/// counter, so ids are stable and monotonic for good.
fn record_event(task: &mut ChatTask, before: (TaskPhase, Option<TaskWaitReason>, Option<String>)) {
    if event_fingerprint(task) == before {
        return;
    }
    let Some(kind) = notable_event(task) else {
        return;
    };
    task.event_seq += 1;
    task.event = Some(TaskEvent {
        id: format!("e{}", task.event_seq),
        kind,
        at: chrono::Utc::now().timestamp_millis(),
    });
}

/// Why a record cannot be archived, in the user's terms.
fn archive_refusal(task: &ChatTask) -> String {
    // A live run is the first refusal even before its opening input is
    // marked processed (the driver settles that mark right after BeginRun).
    if matches!(
        task.phase,
        TaskPhase::Running | TaskPhase::Stopping | TaskPhase::Reworking
    ) {
        return "it is still running".into();
    }
    if task.unprocessed_inputs() > 0 {
        return format!(
            "it still holds {} unprocessed supplement(s)",
            task.unprocessed_inputs()
        );
    }
    match task.phase {
        TaskPhase::PendingCheck | TaskPhase::Reviewing => "its work still awaits a check".into(),
        TaskPhase::Waiting => match task.waiting_for.as_ref() {
            Some(TaskWaitReason::Approval) => "it is waiting for an approval".into(),
            Some(TaskWaitReason::Question { .. }) => "it is waiting for an answer".into(),
            Some(TaskWaitReason::Conflict) => "it is waiting on a conflict decision".into(),
            _ => "it is still queued".into(),
        },
        _ => "it is still running".into(),
    }
}

/// The collection directory for a root chat, or `None` for an id the
/// path-safety rule refuses — the only place the layout root is built.
pub(crate) fn collection_dir(data_dir: &Path, root_chat_id: &str) -> Option<PathBuf> {
    if !id_is_path_safe(root_chat_id) {
        return None;
    }
    Some(data_dir.join("orchestration").join(root_chat_id))
}

/// Drop a root chat's whole collection — records, task documents,
/// background, evidence. Missing directories are fine. Called when the
/// owning chat is deleted, after the lifecycle fence has refused every
/// write and the live writers have been shut down (§3.6 pt 5), so nothing
/// can recreate the directory behind this removal.
pub fn delete_collection(data_dir: &Path, root_chat_id: &str) {
    if let Some(dir) = collection_dir(data_dir, root_chat_id) {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// The same-root reference validation a creation must pass: a task source
/// names a task this collection holds (or a path-safe legacy document) —
/// so references reach only this root's tasks and a forged cross-root
/// reference is refused. The seed's `depends_on` edges have their own
/// validator ([`validate_seed_dependencies`]).
fn validate_seed_refs(frame: &CollectionFrame, seed: &TaskSeed) -> Result<(), StoreError> {
    let known = |task_id: &str| frame.tasks.iter().any(|task| task.task_id == task_id);
    match &seed.source {
        TaskSource::Root => {}
        TaskSource::Task { task_id } => {
            if !known(task_id) {
                return Err(StoreError::UnknownTask(task_id.clone()));
            }
        }
        TaskSource::LegacyChild { doc_id } => {
            if !id_is_path_safe(doc_id) {
                return Err(StoreError::PathUnsafe {
                    kind: "legacy document id",
                    id: doc_id.clone(),
                });
            }
            // The unique (root, legacyDocId) index: one task per continued
            // document, so "continue" always returns to the same record.
            if let Some(existing) = frame
                .tasks
                .iter()
                .find(|task| matches!(&task.source, TaskSource::LegacyChild { doc_id: taken } if taken == doc_id))
            {
                return Err(StoreError::LegacySourceTaken {
                    doc_id: doc_id.clone(),
                    task_id: existing.task_id.clone(),
                });
            }
        }
    }
    Ok(())
}

/// The dependency edges a creation seed carries (task 27): every target is
/// a task of this collection — the same refusal a forged source takes —
/// the creator can see it, and no edge is a self-edge, a repeat, or a
/// cycle through the records' own edges. A missing target keeps the
/// store's unknown-task refusal; the rest carry the dependency refusal.
fn validate_seed_dependencies(
    tasks: &[ChatTask],
    task_id: &str,
    seed: &TaskSeed,
) -> Result<(), StoreError> {
    match crate::orchestration::dependencies::validate_edges(
        tasks,
        task_id,
        &seed.depends_on,
        seed.created_by,
    ) {
        Ok(()) => Ok(()),
        Err(crate::orchestration::dependencies::DependencyRefusal::UnknownTarget {
            other, ..
        }) => Err(StoreError::UnknownTask(other)),
        Err(refusal) => Err(refusal.into()),
    }
}

/// The load-time frame check: every record must belong to this root and be
/// shaped as the store writes it. Anything else keeps the file untouched
/// and blocks the collection — a forged or damaged frame is never silently
/// dropped.
fn validate_frame(frame: &CollectionFrame, root: &str) -> Result<(), StoreError> {
    let corrupt = |reason: String| StoreError::Corrupt {
        root: root.to_string(),
        reason,
    };
    let mut seen = HashSet::new();
    for task in &frame.tasks {
        if task.root_chat_id != root {
            return Err(corrupt(format!(
                "task {} names root {:?}, not this collection's root — a forged cross-root record",
                task.task_id, task.root_chat_id
            )));
        }
        if uuid::Uuid::parse_str(&task.task_id).is_err() {
            return Err(corrupt(format!(
                "task id {:?} is not a UUID; engine-minted task ids always are",
                task.task_id
            )));
        }
        if !seen.insert(task.task_id.as_str()) {
            return Err(corrupt(format!(
                "task {} appears more than once in the frame",
                task.task_id
            )));
        }
    }
    // The (root, legacyDocId) index is unique: a frame continuing one
    // legacy document into two tasks is not one the writer could commit.
    let mut legacy = HashSet::new();
    for task in &frame.tasks {
        if let TaskSource::LegacyChild { doc_id } = &task.source
            && !legacy.insert(doc_id.as_str())
        {
            return Err(corrupt(format!(
                "legacy document {doc_id:?} continues into more than one task; the (rootChatId, legacyDocId) index is unique"
            )));
        }
    }
    // Every record's dependency edges (task 27) must be ones the writer
    // could have committed: each target a task of this frame, no
    // self-edge, no repeat, no cycle. The creation path validates the
    // same rule, so a frame holding an edge it refuses is damage.
    for task in &frame.tasks {
        if let Err(refusal) = crate::orchestration::dependencies::validate_edges(
            &frame.tasks,
            &task.task_id,
            &task.depends_on,
            task.created_by,
        ) {
            return Err(corrupt(format!(
                "task {} holds a dependency edge the writer could not have committed: {refusal}",
                task.task_id
            )));
        }
    }
    for receipt in &frame.receipts {
        if receipt.request_id.is_empty() {
            return Err(corrupt("a receipt names an empty requestId".to_string()));
        }
        if !frame
            .tasks
            .iter()
            .any(|task| task.task_id == receipt.task_id)
        {
            return Err(corrupt(format!(
                "a receipt names task {}, which the frame does not hold",
                receipt.task_id
            )));
        }
    }
    for receipt in &frame.share_receipts {
        if receipt.request_id.is_empty() {
            return Err(corrupt(
                "a share receipt names an empty requestId".to_string(),
            ));
        }
        if !frame
            .tasks
            .iter()
            .any(|task| task.task_id == receipt.task_id)
        {
            return Err(corrupt(format!(
                "a share receipt names task {}, which the frame does not hold",
                receipt.task_id
            )));
        }
    }
    for receipt in &frame.tool_receipts {
        if receipt.request_id.is_empty() || receipt.action.is_empty() {
            return Err(corrupt(
                "a tool receipt names an empty requestId or action".to_string(),
            ));
        }
        if !frame
            .tasks
            .iter()
            .any(|task| task.task_id == receipt.task_id)
        {
            return Err(corrupt(format!(
                "a tool receipt names task {}, which the frame does not hold",
                receipt.task_id
            )));
        }
    }
    let mut send_ids = HashSet::new();
    for record in &frame.send_records {
        if record.request_id.is_empty() {
            return Err(corrupt(
                "a send record names an empty requestId".to_string(),
            ));
        }
        if record.fingerprint.is_empty() {
            return Err(corrupt(format!(
                "send record {} carries no input fingerprint",
                record.request_id
            )));
        }
        if !send_ids.insert(record.request_id.as_str()) {
            return Err(corrupt(format!(
                "send record {} appears more than once in the frame",
                record.request_id
            )));
        }
    }
    if let Some(runs) = frame.parallel_runs
        && !(1..=crate::subagents::MAX_RUNNING_CHILDREN).contains(&runs)
    {
        return Err(corrupt(format!(
            "the stored parallel limit {runs} is outside 1–{}",
            crate::subagents::MAX_RUNNING_CHILDREN
        )));
    }
    let mut timeline_ids = HashSet::new();
    let mut last_seq = 0u64;
    for entry in &frame.timeline {
        if entry.id.is_empty() || !id_is_path_safe(&entry.id) {
            return Err(corrupt(format!(
                "timeline record {:?} is not path-safe",
                entry.id
            )));
        }
        if !timeline_ids.insert(entry.id.as_str()) {
            return Err(corrupt(format!(
                "timeline record {} appears more than once in the frame",
                entry.id
            )));
        }
        if entry.seq <= last_seq {
            return Err(corrupt(format!(
                "timeline record {} carries non-monotonic seq {}",
                entry.id, entry.seq
            )));
        }
        last_seq = entry.seq;
        if let Some(task_id) = &entry.task_id
            && !frame.tasks.iter().any(|task| task.task_id == *task_id)
        {
            return Err(corrupt(format!(
                "timeline record {} names task {}, which the frame does not hold",
                entry.id, task_id
            )));
        }
    }
    if frame.timeline_cursor > last_seq {
        return Err(corrupt(format!(
            "the timeline cursor {} is past the last record seq {last_seq}",
            frame.timeline_cursor
        )));
    }
    let mut report_ids = HashSet::new();
    let mut timeline_ids = HashSet::new();
    for report in &frame.report_index {
        if report.report_id.is_empty() || !id_is_path_safe(&report.report_id) {
            return Err(corrupt(format!(
                "report {:?} is not path-safe",
                report.report_id
            )));
        }
        if report.timeline_id.is_empty() || !id_is_path_safe(&report.timeline_id) {
            return Err(corrupt(format!(
                "report {} timeline id {:?} is not path-safe",
                report.report_id, report.timeline_id
            )));
        }
        if !report_ids.insert(report.report_id.as_str()) {
            return Err(corrupt(format!(
                "report {} appears more than once in the frame",
                report.report_id
            )));
        }
        if !timeline_ids.insert(report.timeline_id.as_str()) {
            return Err(corrupt(format!(
                "report timeline {} appears more than once in the frame",
                report.timeline_id
            )));
        }
        if let Some(task_id) = &report.task_id
            && !frame.tasks.iter().any(|task| task.task_id == *task_id)
        {
            return Err(corrupt(format!(
                "report {} names task {}, which the frame does not hold",
                report.report_id, task_id
            )));
        }
    }
    Ok(())
}

/// A rework defect note committed atomically with its review verdict and report.
pub(crate) struct PendingRework<'a> {
    pub request_id: &'a str,
    pub input_id: &'a str,
    pub payload: &'a str,
}

fn snapshot_file(path: &Path) -> Option<Vec<u8>> {
    std::fs::read(path).ok()
}

fn restore_file(path: &Path, previous: Option<Vec<u8>>) {
    match previous {
        Some(bytes) => {
            if let Err(error) = write_atomic(path, &bytes) {
                tracing::warn!(
                    target: "holt::orchestration",
                    path = %path.display(),
                    %error,
                    "failed to restore previous file body after commit failure"
                );
            }
        }
        None => {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The content fingerprint a send's dedup record carries — the same
/// function the store compares on replay, exposed so a caller can look a
/// receipt up BEFORE writing anything (a create retried under the same
/// requestId must find the task its first attempt minted, not mint
/// another).
pub fn payload_fingerprint(payload: &str) -> String {
    fingerprint(payload.as_bytes())
}

fn fingerprint(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use holt_core::ai::types::{RoleUser, UserContent, UserMessage};
    use holt_proto::{INITIAL_REVISION, TaskAccess, TaskCreator, TaskPhase};

    const ROOT: &str = "root-chat-1";

    fn seed(title: &str) -> TaskSeed {
        TaskSeed {
            title: title.into(),
            source: TaskSource::Root,
            source_revision: 0,
            created_by: TaskCreator::MainAgent,
            access: TaskAccess::Development,
            managed: true,
            objective: format!("{title} objective"),
            criteria: vec!["criteria met".into()],
            depends_on: vec![],
        }
    }

    fn user_message(text: &str) -> AgentMessage {
        AgentMessage::User(UserMessage {
            role: RoleUser,
            content: UserContent::Text(text.into()),
            timestamp: 1,
        })
    }

    fn state_path(dir: &Path, root: &str) -> PathBuf {
        dir.join("orchestration").join(root).join("state.json")
    }

    /// Reopen the collection from scratch — the after-a-restart read.
    fn reopened_collection(dir: &Path, root: &str) -> TaskCollection {
        TaskCollection::open(dir, root).expect("reopen")
    }

    #[test]
    fn orchestration_store_missing_directory_reads_empty_and_first_write_creates_the_collection() {
        let dir = tempfile::tempdir().unwrap();
        let collection = TaskCollection::open(dir.path(), ROOT).unwrap();
        let snapshot = collection.snapshot();
        assert_eq!(snapshot.version, 0);
        assert!(snapshot.tasks.is_empty());
        assert_eq!(collection.root_chat_id(), ROOT);

        let task = collection
            .create_task(seed("Search box"), b"the background")
            .unwrap();
        assert_eq!(task.root_chat_id, ROOT);
        assert_eq!(task.phase, TaskPhase::Idle);
        assert_eq!(task.revision, INITIAL_REVISION);
        assert_eq!(collection.snapshot().version, 1);
        assert_eq!(collection.snapshot().tasks.len(), 1);

        // Reopen sees exactly the committed frame.
        let reopened = reopened_collection(dir.path(), ROOT);
        assert_eq!(reopened.snapshot().version, 1);
        assert_eq!(reopened.snapshot().tasks, vec![task.clone()]);

        // The background landed as the task's own document, outside the
        // frame.
        assert_eq!(
            reopened.task_background(task.task_id.as_str()).unwrap(),
            Some(b"the background".to_vec())
        );
        let frame_text =
            String::from_utf8(std::fs::read(state_path(dir.path(), ROOT)).unwrap()).unwrap();
        assert!(
            !frame_text.contains("the background"),
            "the background must not enter the state frame: {frame_text}"
        );
    }

    /// AC-02 (dedup half): re-delivering the same input produces exactly
    /// one change — the replay returns the original receipt and the frame
    /// version stands; a different payload under the same requestId is
    /// refused, and a second requestId carrying an input the task already
    /// holds is refused by the state machine.
    #[test]
    fn orchestration_store_redelivering_the_same_input_produces_exactly_one_change() {
        let dir = tempfile::tempdir().unwrap();
        let collection = TaskCollection::open(dir.path(), ROOT).unwrap();
        let task = collection.create_task(seed("Pinyin search"), b"").unwrap();

        let receipt = collection
            .deliver_input("req-1", &task.task_id, "input-1", "also cover tones")
            .unwrap();
        assert_eq!(
            receipt,
            DeliveryReceipt {
                task_id: task.task_id.clone(),
                input_id: "input-1".into(),
            }
        );
        let after_first = collection.snapshot();
        assert_eq!(after_first.version, 2);
        assert_eq!(after_first.tasks[0].inbox.len(), 1);
        assert_eq!(after_first.tasks[0].inbox[0].input_id, "input-1");

        // Same requestId, same payload: the original receipt replays and
        // nothing changes — not the frame, not the inbox.
        let replay = collection
            .deliver_input("req-1", &task.task_id, "input-1", "also cover tones")
            .unwrap();
        assert_eq!(replay, receipt);
        assert_eq!(collection.snapshot(), after_first);

        // Same requestId, different content: refused, nothing changes.
        let error = collection
            .deliver_input("req-1", &task.task_id, "input-1", "different content")
            .unwrap_err();
        assert!(
            matches!(error, StoreError::RequestConflict(ref id) if id == "req-1"),
            "{error}"
        );
        assert_eq!(collection.snapshot(), after_first);

        // A new requestId carrying an input the task already holds is
        // refused by the state machine's delivery dedup.
        let error = collection
            .deliver_input("req-2", &task.task_id, "input-1", "same text, new send")
            .unwrap_err();
        assert!(
            matches!(
                error,
                StoreError::Transition(TransitionError::DuplicateInput { .. })
            ),
            "{error}"
        );
        assert_eq!(collection.snapshot(), after_first);

        // Reopen: exactly one inbox entry and one receipt survived.
        let reopened = reopened_collection(dir.path(), ROOT);
        assert_eq!(reopened.snapshot(), after_first);
    }

    /// AC-02 (forgery half): a seed referencing a task another root holds
    /// (or any unknown task) is refused before anything is written, every
    /// id that would build a path is checked so escapes fail without
    /// writing, and a forged cross-root record inside `state.json` blocks
    /// the collection with the file kept.
    #[test]
    fn orchestration_store_forged_cross_root_references_and_path_escapes_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let collection = TaskCollection::open(dir.path(), ROOT).unwrap();
        let task = collection.create_task(seed("Pinyin search"), b"").unwrap();
        let before = std::fs::read(state_path(dir.path(), ROOT)).unwrap();

        // A source naming a task that does not exist here — the shape a
        // cross-root forgery takes — is refused, nothing registered.
        let foreign = seed("Forged source");
        let error = collection
            .create_task(
                TaskSeed {
                    source: TaskSource::Task {
                        task_id: "11111111-1111-1111-1111-111111111111".into(),
                    },
                    ..foreign.clone()
                },
                b"",
            )
            .unwrap_err();
        assert!(matches!(error, StoreError::UnknownTask(_)), "{error}");
        // Same for a prerequisite that does not exist here.
        let error = collection
            .create_task(
                TaskSeed {
                    depends_on: vec!["22222222-2222-2222-2222-222222222222".into()],
                    ..foreign
                },
                b"",
            )
            .unwrap_err();
        assert!(matches!(error, StoreError::UnknownTask(_)), "{error}");
        assert_eq!(collection.snapshot().tasks.len(), 1);
        assert_eq!(std::fs::read(state_path(dir.path(), ROOT)).unwrap(), before);

        // Path escape: every path-building id is checked, nothing written.
        for (kind, task_id, run_id, evidence_id) in [
            ("task id", "../../escape", "run-1", "ev-1"),
            ("run id", task.task_id.as_str(), "../../escape", "ev-1"),
            (
                "evidence id",
                task.task_id.as_str(),
                "run-1",
                "x/../../escape",
            ),
        ] {
            let error = collection
                .write_evidence(task_id, run_id, evidence_id, b"payload")
                .unwrap_err();
            assert!(
                matches!(error, StoreError::PathUnsafe { kind: got, .. } if got == kind),
                "{kind}: {error}"
            );
        }
        // A frame-only id (deliver_input's task reference never builds a
        // path) cannot exist and is refused as unknown — the path-safety
        // check guards exactly the calls that would build one.
        let error = collection
            .deliver_input("req-9", "../../escape", "input-9", "text")
            .unwrap_err();
        assert!(matches!(error, StoreError::UnknownTask(_)), "{error}");
        let error = TaskCollection::open(dir.path(), "../escape").unwrap_err();
        assert!(
            matches!(
                error,
                StoreError::PathUnsafe {
                    kind: "root chat id",
                    ..
                }
            ),
            "{error}"
        );
        // A legacy source document id is path-checked too.
        let error = collection
            .create_task(
                TaskSeed {
                    source: TaskSource::LegacyChild {
                        doc_id: "../escape".into(),
                    },
                    ..seed("Forged legacy")
                },
                b"",
            )
            .unwrap_err();
        assert!(
            matches!(
                error,
                StoreError::PathUnsafe {
                    kind: "legacy document id",
                    ..
                }
            ),
            "{error}"
        );
        assert_eq!(std::fs::read(state_path(dir.path(), ROOT)).unwrap(), before);
        assert!(!dir.path().join("escape").exists());
        assert!(!dir.path().join("orchestration").join("escape").exists());

        // A forged cross-root record inside the frame blocks the whole
        // collection: the file stays, the error names both roots.
        let forged = ChatTask::new(
            "other-root".into(),
            "33333333-3333-3333-3333-333333333333".into(),
            seed("Forged record"),
        );
        let frame = serde_json::json!({
            "version": 7,
            "tasks": [forged],
            "receipts": []
        });
        let forged_root = "root-chat-forged";
        std::fs::create_dir_all(dir.path().join("orchestration").join(forged_root)).unwrap();
        let forged_path = state_path(dir.path(), forged_root);
        std::fs::write(&forged_path, serde_json::to_vec_pretty(&frame).unwrap()).unwrap();
        let forged_bytes = std::fs::read(&forged_path).unwrap();
        let error = TaskCollection::open(dir.path(), forged_root).unwrap_err();
        let StoreError::Corrupt { root, reason } = &error else {
            panic!("expected Corrupt, got {error}")
        };
        assert_eq!(root, forged_root);
        assert!(reason.contains("other-root"), "{reason}");
        assert!(reason.contains("forged cross-root"), "{reason}");
        assert_eq!(std::fs::read(&forged_path).unwrap(), forged_bytes);

        // Unparsable state.json: same keep-and-block treatment.
        let corrupt_root = "root-chat-corrupt";
        let corrupt_path = state_path(dir.path(), corrupt_root);
        std::fs::create_dir_all(corrupt_path.parent().unwrap()).unwrap();
        std::fs::write(&corrupt_path, "{\"version\":1,\"tasks\":").unwrap();
        let corrupt_bytes = std::fs::read(&corrupt_path).unwrap();
        let error = TaskCollection::open(dir.path(), corrupt_root).unwrap_err();
        assert!(matches!(error, StoreError::Corrupt { .. }), "{error}");
        assert_eq!(std::fs::read(&corrupt_path).unwrap(), corrupt_bytes);
    }

    /// The two shape checks the load-time frame validation performs beyond
    /// the forged-root check: a task id the engine could never have minted
    /// (not a UUID) and the same task id twice — both block the collection
    /// with the file kept.
    #[test]
    fn orchestration_store_uuid_and_duplicate_frame_checks_block_the_collection() {
        let dir = tempfile::tempdir().unwrap();

        // The root matches, the task id does not: hand-minted or damaged.
        let non_uuid_root = "root-chat-non-uuid";
        let frame = serde_json::json!({
            "version": 1,
            "tasks": [{
                "rootChatId": non_uuid_root,
                "taskId": "task-1",
                "source": { "kind": "root" },
                "createdBy": "mainAgent",
                "title": "Hand written",
                "access": "development",
                "managed": true,
                "objective": "written by hand",
                "criteria": [],
                "revision": 1,
                "phase": "idle",
            }],
            "receipts": []
        });
        let path = state_path(dir.path(), non_uuid_root);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_vec_pretty(&frame).unwrap()).unwrap();
        let before = std::fs::read(&path).unwrap();
        let error = TaskCollection::open(dir.path(), non_uuid_root).unwrap_err();
        let StoreError::Corrupt { root, reason } = &error else {
            panic!("expected Corrupt, got {error}")
        };
        assert_eq!(root, non_uuid_root);
        assert!(reason.contains("task-1"), "{reason}");
        assert!(reason.contains("is not a UUID"), "{reason}");
        assert_eq!(std::fs::read(&path).unwrap(), before);

        // The same task id twice: whichever copy a reader picked, the
        // frame is not one the writer could have committed.
        let duplicate_root = "root-chat-duplicate";
        let task = ChatTask::new(
            duplicate_root.into(),
            "55555555-5555-5555-5555-555555555555".into(),
            seed("Duplicated record"),
        );
        let frame = serde_json::json!({
            "version": 2,
            "tasks": [task, task],
            "receipts": []
        });
        let path = state_path(dir.path(), duplicate_root);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_vec_pretty(&frame).unwrap()).unwrap();
        let before = std::fs::read(&path).unwrap();
        let error = TaskCollection::open(dir.path(), duplicate_root).unwrap_err();
        let StoreError::Corrupt { root, reason } = &error else {
            panic!("expected Corrupt, got {error}")
        };
        assert_eq!(root, duplicate_root);
        assert!(reason.contains("appears more than once"), "{reason}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    /// A frame that lost its records — valid JSON without the `tasks` or
    /// `receipts` the writer always emits, or a zero-byte file — is
    /// damage, never an empty collection: opening blocks on it with the
    /// file kept, so the next commit cannot overwrite what the damage
    /// removed.
    #[test]
    fn orchestration_store_a_frame_that_lost_its_records_or_bytes_is_kept_and_blocked() {
        let dir = tempfile::tempdir().unwrap();

        // Valid JSON, but the task and receipt records are gone.
        let recordless_root = "root-chat-recordless";
        let path = state_path(dir.path(), recordless_root);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{\"version\":3}").unwrap();
        let before = std::fs::read(&path).unwrap();
        let error = TaskCollection::open(dir.path(), recordless_root).unwrap_err();
        let StoreError::Corrupt { root, reason } = &error else {
            panic!("expected Corrupt, got {error}")
        };
        assert_eq!(root, recordless_root);
        assert!(reason.contains("missing field"), "{reason}");
        assert_eq!(std::fs::read(&path).unwrap(), before);

        // A zero-byte state.json is outside damage, not a fresh
        // collection — the writer's atomic replace never lands one.
        let empty_root = "root-chat-empty";
        let path = state_path(dir.path(), empty_root);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "").unwrap();
        let error = TaskCollection::open(dir.path(), empty_root).unwrap_err();
        assert!(matches!(error, StoreError::Corrupt { .. }), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), Vec::<u8>::new());
    }

    /// A task's History reuses the per-chat document format exactly: the
    /// version header line, the upstream message shape, the tolerant
    /// replay. Only a registered task's History can be written, and a
    /// hostile task id is refused before any path is built.
    #[test]
    fn orchestration_store_task_history_reuses_the_history_document_format() {
        let dir = tempfile::tempdir().unwrap();
        let collection = TaskCollection::open(dir.path(), ROOT).unwrap();
        let task = collection.create_task(seed("Pinyin search"), b"").unwrap();

        // Nothing ran yet: the History reads empty.
        assert!(collection.task_history(&task.task_id).unwrap().is_empty());
        collection
            .append_task_history(&task.task_id, &user_message("compare placements"))
            .unwrap();
        collection
            .append_task_history(&task.task_id, &user_message("also consider the sidebar"))
            .unwrap();
        let messages = collection.task_history(&task.task_id).unwrap();
        assert_eq!(messages.len(), 2);

        // The file is the History format itself: version header, message
        // entries in the upstream serde shape.
        let path = collection.task_history_path(&task.task_id).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let mut lines = text.lines();
        let header: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(header["version"], serde_json::json!(1));
        let entries: Vec<serde_json::Value> = lines
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|entry| entry["kind"] == "message"));
        assert_eq!(entries[0]["entry"]["role"], "user");

        // Registration gates the document: no history for an unregistered
        // task, and a hostile id never builds a path.
        let error = collection
            .append_task_history("44444444-4444-4444-4444-444444444444", &user_message("x"))
            .unwrap_err();
        assert!(matches!(error, StoreError::UnknownTask(_)), "{error}");
        let error = collection.task_history("../escape").unwrap_err();
        assert!(
            matches!(
                error,
                StoreError::PathUnsafe {
                    kind: "task id",
                    ..
                }
            ),
            "{error}"
        );
        assert!(
            !dir.path()
                .join("orchestration")
                .join(ROOT)
                .join("tasks")
                .join("escape")
                .exists()
        );
    }

    /// AC-01 (large-object failure): a background write that fails leaves
    /// no half task — nothing is registered, the existing frame is
    /// byte-for-byte unchanged, and after storage recovers the next
    /// creation succeeds. An evidence write that fails commits no
    /// reference either.
    #[cfg(unix)]
    #[test]
    fn orchestration_store_large_object_write_failure_leaves_no_half_task() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let collection = TaskCollection::open(dir.path(), ROOT).unwrap();
        let task = collection.create_task(seed("Pinyin search"), b"").unwrap();

        // Land one evidence blob so its run directory exists, then wedge
        // that run directory — where the blob's temp file is written.
        collection
            .write_evidence(&task.task_id, "run-1", "ev-1", b"first patch")
            .unwrap();
        // The last committed state is the baseline the failures must
        // leave untouched.
        let committed = std::fs::read(state_path(dir.path(), ROOT)).unwrap();
        let run_dir = dir
            .path()
            .join("orchestration")
            .join(ROOT)
            .join("tasks")
            .join(&task.task_id)
            .join("evidence")
            .join("run-1");
        assert!(run_dir.is_dir());
        std::fs::set_permissions(&run_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

        let error = collection
            .write_evidence(&task.task_id, "run-1", "ev-2", b"second patch")
            .unwrap_err();
        assert!(
            error.to_string().contains("Permission denied") || error.to_string().contains("denied"),
            "{error}"
        );
        std::fs::set_permissions(&run_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        // The frame never moved: no half reference, existing data intact.
        assert_eq!(collection.snapshot().tasks[0].evidence_refs.len(), 1);
        assert_eq!(
            std::fs::read(state_path(dir.path(), ROOT)).unwrap(),
            committed
        );

        // Wedge the tasks directory: the background (the large object) is
        // what fails, and the registration must never have run.
        let tasks_dir = dir.path().join("orchestration").join(ROOT).join("tasks");
        std::fs::set_permissions(&tasks_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let error = collection
            .create_task(seed("Second task"), b"background that cannot land")
            .unwrap_err();
        assert!(error.to_string().contains("denied"), "{error}");
        std::fs::set_permissions(&tasks_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Reopen: no half task, the first task untouched.
        let reopened = reopened_collection(dir.path(), ROOT);
        assert_eq!(reopened.snapshot().tasks.len(), 1);
        let reopened_task = &reopened.snapshot().tasks[0];
        assert_eq!(reopened_task.task_id, task.task_id);
        assert_eq!(reopened_task.evidence_refs.len(), 1);
        assert_eq!(
            std::fs::read(state_path(dir.path(), ROOT)).unwrap(),
            committed
        );

        // Storage recovered: the same creation and evidence write now run.
        let second = collection
            .create_task(seed("Second task"), b"background")
            .unwrap();
        collection
            .write_evidence(&task.task_id, "run-1", "ev-2", b"second patch")
            .unwrap();
        assert_eq!(collection.snapshot().tasks.len(), 2);
        assert_eq!(collection.snapshot().tasks[0].evidence_refs.len(), 2);
        let reopened = reopened_collection(dir.path(), ROOT);
        assert_eq!(reopened.snapshot().tasks.len(), 2);
        assert!(
            reopened
                .snapshot()
                .tasks
                .iter()
                .any(|task| task.task_id == second.task_id)
        );
    }

    /// AC-01 (index failure): with the state-frame commit wedged, both a
    /// creation and an evidence write fail AFTER their large object
    /// landed — and reopening shows the last committed frame unchanged,
    /// with no half task and no half reference. Storage recovering lifts
    /// the wedge without losing the orphans' data.
    #[cfg(unix)]
    #[test]
    fn orchestration_store_index_commit_failure_keeps_existing_data_and_registers_nothing() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let collection = TaskCollection::open(dir.path(), ROOT).unwrap();
        let task = collection.create_task(seed("Pinyin search"), b"").unwrap();
        let committed = std::fs::read(state_path(dir.path(), ROOT)).unwrap();

        // Wedge exactly the index: the collection directory holds
        // state.json, while the tasks subtree stays writable so the large
        // objects land and only the reference commit fails.
        let root_dir = dir.path().join("orchestration").join(ROOT);
        std::fs::set_permissions(&root_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

        let error = collection
            .create_task(seed("Second task"), b"orphaned background")
            .unwrap_err();
        assert!(error.to_string().contains("denied"), "{error}");
        let error = collection
            .write_evidence(&task.task_id, "run-1", "ev-1", b"orphaned patch")
            .unwrap_err();
        assert!(error.to_string().contains("denied"), "{error}");

        // The large objects did land — safe orphans, no references.
        let task_dir = root_dir.join("tasks").join(&task.task_id);
        assert!(
            task_dir
                .join("evidence")
                .join("run-1")
                .join("ev-1")
                .exists()
        );
        let orphan_dirs: Vec<_> = std::fs::read_dir(root_dir.join("tasks"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            orphan_dirs.iter().any(|name| name != &task.task_id),
            "the second task's background landed as an orphan: {orphan_dirs:?}"
        );

        std::fs::set_permissions(&root_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Reopen: the last committed frame, byte-for-byte — no half task,
        // no half reference, existing data unchanged.
        let reopened = reopened_collection(dir.path(), ROOT);
        assert_eq!(reopened.snapshot().tasks.len(), 1);
        assert_eq!(reopened.snapshot().tasks[0].task_id, task.task_id);
        assert_eq!(reopened.snapshot().tasks[0].evidence_refs.len(), 0);
        assert_eq!(reopened.snapshot().version, 1);
        assert_eq!(
            std::fs::read(state_path(dir.path(), ROOT)).unwrap(),
            committed
        );

        // Storage recovered: the same writes now commit.
        let second = collection
            .create_task(seed("Second task"), b"background")
            .unwrap();
        collection
            .write_evidence(&task.task_id, "run-1", "ev-1", b"orphaned patch")
            .unwrap();
        let reopened = reopened_collection(dir.path(), ROOT);
        assert_eq!(reopened.snapshot().tasks.len(), 2);
        assert_eq!(reopened.snapshot().tasks[0].evidence_refs.len(), 1);
        assert!(
            reopened
                .snapshot()
                .tasks
                .iter()
                .any(|task| task.task_id == second.task_id)
        );
    }

    /// The (root, legacyDocId) index is unique: creating a second task for
    /// a legacy document is refused and names the existing continuation,
    /// and a frame carrying one document twice is damage the writer could
    /// never commit — it blocks the collection with the file kept.
    #[test]
    fn orchestration_legacy_a_legacy_document_continues_into_exactly_one_task() {
        let dir = tempfile::tempdir().unwrap();
        let collection = TaskCollection::open(dir.path(), ROOT).unwrap();
        let doc_id = "chat-1--sub--11111111-1111-1111-1111-111111111101";
        let mut legacy = seed("Continued investigation");
        legacy.source = TaskSource::LegacyChild {
            doc_id: doc_id.into(),
        };
        let task = collection.create_task(legacy.clone(), b"").unwrap();
        let committed = std::fs::read(state_path(dir.path(), ROOT)).unwrap();

        let error = collection.create_task(legacy, b"").unwrap_err();
        let StoreError::LegacySourceTaken {
            doc_id: taken,
            task_id,
        } = &error
        else {
            panic!("expected LegacySourceTaken, got {error}")
        };
        assert_eq!(taken, doc_id);
        assert_eq!(task_id, &task.task_id);
        // The refusal changed nothing: one task, the frame byte-for-byte.
        assert_eq!(collection.snapshot().tasks.len(), 1);
        assert_eq!(
            std::fs::read(state_path(dir.path(), ROOT)).unwrap(),
            committed
        );

        // A frame continuing one document into two tasks is damage.
        let duplicate_root = "root-chat-legacy-duplicate";
        let first = ChatTask::new(
            duplicate_root.into(),
            "66666666-6666-6666-6666-666666666666".into(),
            TaskSeed {
                source: TaskSource::LegacyChild {
                    doc_id: doc_id.into(),
                },
                ..seed("First continuation")
            },
        );
        let second = ChatTask::new(
            duplicate_root.into(),
            "77777777-7777-7777-7777-777777777777".into(),
            TaskSeed {
                source: TaskSource::LegacyChild {
                    doc_id: doc_id.into(),
                },
                ..seed("Second continuation")
            },
        );
        let frame = serde_json::json!({
            "version": 1,
            "tasks": [first, second],
            "receipts": []
        });
        let path = state_path(dir.path(), duplicate_root);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_vec_pretty(&frame).unwrap()).unwrap();
        let before = std::fs::read(&path).unwrap();
        let error = TaskCollection::open(dir.path(), duplicate_root).unwrap_err();
        let StoreError::Corrupt { root, reason } = &error else {
            panic!("expected Corrupt, got {error}")
        };
        assert_eq!(root, duplicate_root);
        assert!(
            reason.contains("continues into more than one task"),
            "{reason}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    /// A supplement payload reuses the store's document discipline: both
    /// path-building ids are checked before any path is built, registration
    /// gates the write, and a round trip reads back what landed.
    #[test]
    fn orchestration_store_input_payloads_are_path_checked_and_registration_gated() {
        let dir = tempfile::tempdir().unwrap();
        let collection = TaskCollection::open(dir.path(), ROOT).unwrap();
        let task = collection.create_task(seed("Pinyin search"), b"").unwrap();

        // Happy path: write, read back, remove.
        collection
            .write_input_payload(&task.task_id, "input-1", "also cover tones")
            .unwrap();
        assert_eq!(
            collection.input_payload(&task.task_id, "input-1").unwrap(),
            Some("also cover tones".to_string())
        );
        assert!(
            dir.path()
                .join("orchestration")
                .join(ROOT)
                .join("tasks")
                .join(&task.task_id)
                .join("inputs")
                .join("input-1.txt")
                .is_file()
        );
        assert_eq!(
            collection.input_payload(&task.task_id, "input-9").unwrap(),
            None
        );
        collection.remove_input_payload(&task.task_id, "input-1");
        assert_eq!(
            collection.input_payload(&task.task_id, "input-1").unwrap(),
            None
        );

        // A hostile input id never builds a path.
        let error = collection
            .write_input_payload(&task.task_id, "../../escape", "x")
            .unwrap_err();
        assert!(
            matches!(
                error,
                StoreError::PathUnsafe {
                    kind: "input id",
                    ..
                }
            ),
            "{error}"
        );
        // A hostile task id is refused by the task-dir check first.
        let error = collection
            .write_input_payload("../escape", "input-1", "x")
            .unwrap_err();
        assert!(
            matches!(
                error,
                StoreError::PathUnsafe {
                    kind: "task id",
                    ..
                }
            ),
            "{error}"
        );
        // Registration gates the document: no payload for an unknown task.
        let error = collection
            .write_input_payload("44444444-4444-4444-4444-444444444444", "input-1", "x")
            .unwrap_err();
        assert!(matches!(error, StoreError::UnknownTask(_)), "{error}");
        assert!(!dir.path().join("escape").exists());
        assert!(!dir.path().join("orchestration").join("escape").exists());
    }

    #[test]
    fn orchestration_store_tool_receipts_deduplicate_by_request_id_and_action() {
        let dir = tempfile::tempdir().unwrap();
        let collection = TaskCollection::open(dir.path(), ROOT).unwrap();
        let task = collection.create_task(seed("Pinyin search"), b"").unwrap();

        let adjust_fp = payload_fingerprint("adjust:0:Updated objective");
        let rec = ToolReceiptRecord {
            request_id: "call-1".into(),
            action: "adjust".into(),
            fingerprint: adjust_fp.clone(),
            task_id: task.task_id.clone(),
            outcome_phase: TaskPhase::Idle,
            outcome_revision: 1,
            destination: Some("stays idle until supplemented".into()),
        };
        assert_eq!(collection.record_tool_receipt(rec.clone()).unwrap(), rec);
        let after_first = collection.snapshot();

        // Identical `(request_id, action)` and fingerprint replays with zero frame change.
        assert_eq!(collection.record_tool_receipt(rec.clone()).unwrap(), rec);
        assert_eq!(collection.snapshot(), after_first);

        // Same `request_id` with a DIFFERENT action creates a distinct receipt.
        let stop_rec = ToolReceiptRecord {
            request_id: "call-1".into(),
            action: "stop".into(),
            fingerprint: payload_fingerprint("stop:1"),
            task_id: task.task_id.clone(),
            outcome_phase: TaskPhase::Stopped,
            outcome_revision: 1,
            destination: None,
        };
        assert_eq!(
            collection.record_tool_receipt(stop_rec.clone()).unwrap(),
            stop_rec
        );

        // Same `(request_id, action)` with a different fingerprint is refused.
        let conflict = collection
            .record_tool_receipt(ToolReceiptRecord {
                fingerprint: payload_fingerprint("adjust:0:Different objective"),
                ..rec.clone()
            })
            .unwrap_err();
        assert!(
            matches!(conflict, StoreError::RequestConflict(_)),
            "{conflict}"
        );

        // Survives reopen.
        let reopened = reopened_collection(dir.path(), ROOT);
        assert_eq!(reopened.tool_receipt("call-1", "adjust"), Some(rec));
        assert_eq!(reopened.tool_receipt("call-1", "stop"), Some(stop_rec));
    }

    #[test]
    fn orchestration_send_routing_store_records_dedupe_and_survive_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let collection = TaskCollection::open(dir.path(), ROOT).unwrap();
        let record = collection
            .record_send("send-1", "fingerprint-1", SendDestination::BusyReply)
            .unwrap();
        assert_eq!(
            record,
            SendRecord {
                request_id: "send-1".into(),
                fingerprint: "fingerprint-1".into(),
                destination: SendDestination::BusyReply,
            }
        );
        let after_first = collection.snapshot();

        // Same id and content replays the destination chosen first even if
        // the caller computed another one now; nothing changes.
        let replay = collection
            .record_send("send-1", "fingerprint-1", SendDestination::Queue)
            .unwrap();
        assert_eq!(replay, record);
        assert_eq!(collection.snapshot(), after_first);

        // Same id with different content is refused without a change.
        let error = collection
            .record_send("send-1", "fingerprint-2", SendDestination::Queue)
            .unwrap_err();
        assert!(
            matches!(error, StoreError::RequestConflict(ref id) if id == "send-1"),
            "{error}"
        );
        assert_eq!(collection.snapshot(), after_first);

        // The route record survives a reopen, and a second send gets its
        // own destination beside it.
        let reopened = reopened_collection(dir.path(), ROOT);
        assert_eq!(reopened.send_record("send-1"), Some(record));
        let second = reopened
            .record_send("send-2", "fingerprint-2", SendDestination::Queue)
            .unwrap();
        assert_eq!(second.destination, SendDestination::Queue);
        assert_eq!(
            reopened_collection(dir.path(), ROOT).send_record("send-2"),
            Some(second)
        );
    }

    #[test]
    fn validate_frame_rejects_path_unsafe_and_duplicate_report_timeline_ids() {
        let mut frame = CollectionFrame {
            version: 1,
            ..Default::default()
        };
        frame.report_index.push(ReportIndexEntry {
            report_id: "report-1".into(),
            task_id: None,
            revision: 0,
            run_id: String::new(),
            verdict: ReportVerdict::NeedsUser,
            timeline_id: "../escape".into(),
            at: 1,
        });
        assert!(validate_frame(&frame, "chat-1").is_err());

        frame.report_index[0].timeline_id = "tl-1".into();
        frame.report_index.push(ReportIndexEntry {
            report_id: "report-2".into(),
            task_id: None,
            revision: 0,
            run_id: String::new(),
            verdict: ReportVerdict::NeedsUser,
            timeline_id: "tl-1".into(),
            at: 2,
        });
        assert!(validate_frame(&frame, "chat-1").is_err());
    }

    #[test]
    fn atomic_rework_verdict_commit_rolls_back_on_stale_run() {
        let dir = tempfile::tempdir().unwrap();
        let collection = TaskCollection::open(dir.path(), "chat-1").unwrap();
        let task = collection
            .create_task(
                holt_proto::TaskSeed {
                    title: "T".into(),
                    source: holt_proto::TaskSource::Root,
                    source_revision: 0,
                    created_by: holt_proto::TaskCreator::MainAgent,
                    access: holt_proto::TaskAccess::Development,
                    managed: true,
                    objective: "obj".into(),
                    criteria: vec!["ok".into()],
                    depends_on: Vec::new(),
                },
                b"",
            )
            .unwrap();
        collection
            .apply_task_action(&task.task_id, TaskAction::Queue)
            .unwrap();
        collection
            .apply_task_action(
                &task.task_id,
                TaskAction::BeginRun {
                    run_id: "run-new".into(),
                },
            )
            .unwrap();
        collection
            .apply_task_action(
                &task.task_id,
                TaskAction::SettleRun {
                    outcome: holt_proto::TaskOutcome::Completed {
                        run_id: "run-new".into(),
                    },
                },
            )
            .unwrap();
        collection
            .apply_task_action(&task.task_id, TaskAction::BeginReview)
            .unwrap();
        let report = TaskReportRecord {
            report_id: "report-task-1-r1-a0".into(),
            root_chat_id: "chat-1".into(),
            task_id: task.task_id.clone(),
            task_title: task.title.clone(),
            revision: 1,
            run_id: "run-old".into(),
            verdict: ReportVerdict::Rework,
            effect: "retry".into(),
            verification: Vec::new(),
            unmet: vec!["fix".into()],
            limits: Vec::new(),
            evidence_refs: Vec::new(),
            usage: Default::default(),
            file_versions: Vec::new(),
            overall_items: Vec::new(),
            at: 10,
        };
        let timeline = NewTimelineRecord {
            id: "report-task-1-r1-a0-timeline".into(),
            kind: TimelineRecordKind::TaskReport,
            request_id: Some("review-1".into()),
            task_id: Some(task.task_id.clone()),
            report_id: Some(report.report_id.clone()),
            prompt: None,
            supersedes: None,
            retry_of: None,
            at: 10,
            visible: true,
            request: None,
        };
        let err = collection.apply_task_action_with_report_and_rework(
            &task.task_id,
            TaskAction::SubmitReview {
                revision: 1,
                verdict: holt_proto::ReviewVerdict::Rework {
                    input_id: "rework-task-1-r1-a1".into(),
                },
            },
            &report,
            timeline,
            Some("run-old"),
            Some(PendingRework {
                request_id: "review-rework-task-1-r1-a1",
                input_id: "rework-task-1-r1-a1",
                payload: "fix it",
            }),
        );
        assert!(err.is_err());
        let saved = collection.snapshot().tasks.into_iter().next().unwrap();
        assert!(saved.inbox.is_empty(), "rework note leaked into inbox");
        assert!(
            collection.report(&report.report_id).unwrap().is_none(),
            "report leaked"
        );
        let input_path = dir
            .path()
            .join("orchestration")
            .join("chat-1")
            .join("tasks")
            .join(&task.task_id)
            .join("inputs")
            .join("rework-task-1-r1-a1.txt");
        assert!(!input_path.exists(), "rework payload leaked to disk");
    }
}
