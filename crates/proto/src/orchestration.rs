//! Orchestration task identity and state (dynamic-orchestration tech design
//! §3.1–§3.2): one stable identity per piece of delegated work under a main
//! chat, carried unchanged across supplements, stops, checks, reviews, and
//! rework passes.
//!
//! Three shape families live here and stay distinct:
//!
//! - the internal record ([`ChatTask`]) — the versioned metadata the engine
//!   holds per task. Message bodies, patches, and command output are not
//!   fields of it: the inbox and evidence entries are references, and the
//!   full text is read on demand from the task's own record;
//! - the external summary ([`TaskSummary`]) — what task lists take. It
//!   carries identities, states, counts, a short title, and short
//!   engine-authored reasons only — never full text, credentials, or
//!   executable instructions;
//! - actions (`TaskAction` and the transitions over it live in
//!   `holt_engine::orchestration::model`) drive the pure state machine.
//!
//! Source (lineage) and execution dependencies (`depends_on`) are
//! independent: the source ending or being cancelled propagates nothing,
//! and a prerequisite's phase is a scheduling fact, not a lineage fact.
//! Interface toggles (tab visibility, `archived`) never enter the state
//! machine.

use serde::{Deserialize, Serialize};

/// The requirements version a fresh task starts at. Requirement changes
/// increment past it; every review verdict names the revision it judged.
pub const INITIAL_REVISION: u32 = 1;

/// Where a task's background came from. Provenance only: the source ending
/// or being cancelled never propagates into the task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum TaskSource {
    /// The owning main chat's own context at creation time.
    Root,
    /// A same-root task: its settled background was copied at creation.
    /// The two tasks stay peers forever.
    Task { task_id: String },
    /// An already-finished ordinary child call continued into this task.
    /// The original document is the read-only prefix; the continued turns
    /// append to the new task's own record.
    LegacyChild { doc_id: String },
}

/// Who created the task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TaskCreator {
    User,
    MainAgent,
}

/// The task's role ceiling. A read-only investigation keeps its ceiling
/// across continuations; development may mount mutating tools, still
/// through the permission gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TaskAccess {
    /// Read-only ceiling: investigation tools only.
    Investigation,
    /// Development ceiling: mutating tools may mount.
    Development,
}

/// The execution phase. The ten transitions the state machine distinguishes
/// are idle / waiting / running / stopping / interrupted / pending-check /
/// reviewing / reworking / passed / failed, plus the rest state a finished
/// stop parks in (`stopped`) — the design's 已停止, which never resumes on
/// its own and needs an explicit continue like the other settled states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TaskPhase {
    /// Nothing in flight: a fresh task, or an independent discussion
    /// between questions.
    Idle,
    /// Admitted but blocked: a slot, a prerequisite, an approval, a
    /// conflict, or the user — `waiting_for` names it.
    Waiting,
    /// A run holds the task; only one writer per task at a time.
    Running,
    /// A stop was requested and the cancel flag is down; tool cleanup is
    /// still to finish.
    Stopping,
    /// The stop finished: written work is kept, nothing retries on its
    /// own, and only an explicit continue lifts it.
    Stopped,
    /// A run or review was cut off without terminal evidence (crash,
    /// quit). Nothing resumes on its own.
    Interrupted,
    /// Managed work finished and awaits the main agent's check.
    PendingCheck,
    /// The review request is in flight.
    Reviewing,
    /// A rework pass on the same objective is queued; the attempt count
    /// already includes it.
    Reworking,
    /// The review passed.
    Passed,
    /// The run failed; the reason is kept and the user may continue.
    Failed,
}

impl TaskPhase {
    /// The task has nothing in flight and never resumes on its own: boot
    /// recovery leaves these alone and only an explicit continue (or a
    /// fresh queue) starts work. Pending-check is deliberately absent —
    /// it is mid-pipeline, not at rest.
    pub fn is_at_rest(self) -> bool {
        matches!(
            self,
            Self::Idle | Self::Stopped | Self::Interrupted | Self::Passed | Self::Failed
        )
    }
}

/// Why the task is waiting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum TaskWaitReason {
    /// Every execution slot of the root chat is busy.
    Slot,
    /// A prerequisite same-root task has not passed yet.
    Prerequisite { task_id: String },
    /// A permission approval of the current run is pending.
    Approval,
    /// A write conflict needs the user to decide.
    Conflict,
    /// The user must answer or decide (rework cap reached, evidence
    /// insufficient, a question card waiting).
    User,
}

/// One supplement's handling state (`已送达 / 待处理 / 已处理`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub enum TaskInputState {
    /// Accepted but not yet confirmed as persisted — the wire state a
    /// submission carries until the delivery ack returns. The engine never
    /// stores an entry in this state.
    Pending,
    /// Persisted in the task's inbox and acknowledged; no run has absorbed
    /// it yet.
    Delivered,
    /// Absorbed by a run and verified satisfied.
    Processed,
}

/// One ordered supplement. A reference only: the requirement text lives in
/// the task's own record, never here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskInput {
    /// The stable input id deliveries are deduplicated by.
    pub input_id: String,
    #[serde(flatten)]
    pub state: TaskInputState,
    /// The run that absorbed the entry, once processed — which run read
    /// it, for recovery dedup and display.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_in_run: Option<String>,
}

/// A settled run's outcome. The `reason` is a short engine-authored note
/// for display (a storage or gate refusal), never model or user text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum TaskOutcome {
    /// The run finished its work. A managed task moves to the review
    /// checkpoint, an independent discussion back to idle — unless
    /// supplements are still unprocessed, which route the task through the
    /// inbox first.
    Completed { run_id: String },
    /// The run failed; the reason is kept and the user may continue.
    Failed { run_id: String, reason: String },
    /// The run was stopped at the user's request. Written work is kept;
    /// the run id names what was stopped (`None` when the stop landed on
    /// a task still waiting for its first run).
    Stopped { run_id: Option<String> },
}

impl TaskOutcome {
    /// The run the outcome names; `None` for a stop that landed before any
    /// run began.
    pub fn run_id(&self) -> Option<&str> {
        match self {
            Self::Completed { run_id } | Self::Failed { run_id, .. } => Some(run_id),
            Self::Stopped { run_id } => run_id.as_deref(),
        }
    }
}

/// One evidence reference. A pointer only: the bytes (patches, command
/// output, test results) stay in the task's own store, indexed by run —
/// never inside the state frame or a summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EvidenceRef {
    /// The run that produced the evidence.
    pub run_id: String,
    /// The stable id inside that run's evidence store.
    pub evidence_id: String,
}

/// A review verdict. A rework verdict names the deduplicated supplement
/// input that carries the defects back to the same task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ReviewVerdict {
    /// The requirements are met, judged from real evidence.
    Approve,
    /// Fixable defects: the named supplement input carries them back.
    Rework { input_id: String },
    /// Evidence missing or a user decision required; the short reason says
    /// which.
    NeedsUser { reason: String },
}

/// A landed review verdict, bound to the revision it judged. Verdicts for
/// any other revision are refused — an old review never survives a
/// requirements change or a stop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskReview {
    pub revision: u32,
    pub verdict: ReviewVerdict,
}

/// How many inbox entries sit in each state. A summary carries counts, not
/// entries — the entries themselves are read from the task's own record.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskInboxDigest {
    pub pending: u32,
    pub delivered: u32,
    pub processed: u32,
}

impl TaskInboxDigest {
    /// Count an inbox by state.
    pub fn of(inbox: &[TaskInput]) -> Self {
        let mut digest = Self::default();
        for input in inbox {
            match input.state {
                TaskInputState::Pending => digest.pending += 1,
                TaskInputState::Delivered => digest.delivered += 1,
                TaskInputState::Processed => digest.processed += 1,
            }
        }
        digest
    }
}

/// The creation parameters a task's identity is minted from. The engine
/// generates the task id; everything else is caller-supplied.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskSeed {
    pub title: String,
    pub source: TaskSource,
    /// The source-side snapshot boundary the inherited background was cut
    /// at — for a [`TaskSource::Task`] source, that task's objective
    /// revision at creation; 0 where no boundary applies.
    pub source_revision: u32,
    pub created_by: TaskCreator,
    pub access: TaskAccess,
    pub managed: bool,
    pub objective: String,
    pub criteria: Vec<String>,
    /// Same-root tasks to wait for before running. Execution scheduling —
    /// independent of `source`, which is lineage.
    pub depends_on: Vec<String>,
}

/// One delegated task's full internal record — the versioned metadata the
/// engine holds per task under a main chat. Tasks never enter
/// `chats.json` and never occupy the ordinary session list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatTask {
    /// The owning main chat.
    pub root_chat_id: String,
    /// The engine-generated task id (a UUID at creation time).
    pub task_id: String,
    /// Where the background came from. Lineage only: the source ending or
    /// being cancelled propagates nothing.
    pub source: TaskSource,
    /// The source-side snapshot boundary (`sourceRevision`); see
    /// [`TaskSeed::source_revision`].
    #[serde(default)]
    pub source_revision: u32,
    pub created_by: TaskCreator,
    /// The short list label. The one free-text field a summary carries.
    pub title: String,
    /// The role ceiling. A read-only investigation keeps it across
    /// continuations.
    pub access: TaskAccess,
    /// Whether the main agent coordinates this task. An independent
    /// discussion starts false and flips at most once, to true; a
    /// main-agent delegation starts true.
    pub managed: bool,
    /// The current objective. Bounded requirement metadata, not a message
    /// log — large text, patches, and command output stay in the task's
    /// own record and its evidence store.
    pub objective: String,
    /// The acceptance criteria the review judges against.
    pub criteria: Vec<String>,
    /// The requirements version. A requirement change increments it and
    /// invalidates every review bound to an older one at once; a
    /// same-objective rework keeps it.
    pub revision: u32,
    pub phase: TaskPhase,
    /// The current run. Kept after a settlement until the next run begins
    /// — the anchor reviews and evidence bind to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// Rework passes spent on the current revision. Reset when the
    /// requirements change, never when a rework continues one.
    #[serde(default)]
    pub attempt: u32,
    /// Why the task is waiting, while `phase` is [`TaskPhase::Waiting`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_for: Option<TaskWaitReason>,
    /// Same-root tasks this task waits for before running. Execution
    /// scheduling — independent of `source`, which is lineage.
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Bookkeeping only: interface toggles set it directly and it never
    /// enters the state machine — archiving never starts or stops work.
    #[serde(default)]
    pub archived: bool,
    /// Ordered supplements, deduplicated by input id. References only.
    #[serde(default)]
    pub inbox: Vec<TaskInput>,
    /// The last settled run's outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<TaskOutcome>,
    /// Evidence the runs produced, indexed by run. References only.
    #[serde(default)]
    pub evidence_refs: Vec<EvidenceRef>,
    /// The last effective review verdict, bound to the revision it judged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<TaskReview>,
    /// The stable report identity the review's projection to the main chat
    /// is read under. Full reports are fetched by it, never embedded here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_id: Option<String>,
}

impl ChatTask {
    /// Mint a task's identity: idle, at [`INITIAL_REVISION`], with an
    /// empty inbox and no run.
    pub fn new(root_chat_id: String, task_id: String, seed: TaskSeed) -> Self {
        Self {
            root_chat_id,
            task_id,
            source: seed.source,
            source_revision: seed.source_revision,
            created_by: seed.created_by,
            title: seed.title,
            access: seed.access,
            managed: seed.managed,
            objective: seed.objective,
            criteria: seed.criteria,
            revision: INITIAL_REVISION,
            phase: TaskPhase::Idle,
            run_id: None,
            attempt: 0,
            waiting_for: None,
            depends_on: seed.depends_on,
            archived: false,
            inbox: Vec::new(),
            outcome: None,
            evidence_refs: Vec::new(),
            review: None,
            report_id: None,
        }
    }

    /// How many inbox entries no run has verified satisfied yet — the ones
    /// that block an old objective's completion and an approve verdict.
    pub fn unprocessed_inputs(&self) -> u32 {
        self.inbox
            .iter()
            .filter(|input| input.state != TaskInputState::Processed)
            .count() as u32
    }

    /// The task-list projection (`列表只取摘要`). Deliberately has no
    /// objective, criteria, inbox entries, or evidence payloads: full text
    /// is fetched on demand from the task's own record and its reports.
    pub fn summary(&self) -> TaskSummary {
        TaskSummary {
            root_chat_id: self.root_chat_id.clone(),
            task_id: self.task_id.clone(),
            title: self.title.clone(),
            source: self.source.clone(),
            created_by: self.created_by,
            access: self.access,
            managed: self.managed,
            revision: self.revision,
            attempt: self.attempt,
            phase: self.phase,
            waiting_for: self.waiting_for.clone(),
            run_id: self.run_id.clone(),
            archived: self.archived,
            inbox: TaskInboxDigest::of(&self.inbox),
            outcome: self.outcome.clone(),
            review: self.review.clone(),
            report_id: self.report_id.clone(),
        }
    }
}

/// The task-list projection of a [`ChatTask`]. It carries identities,
/// states, counts, the short title, and short engine-authored reasons
/// (`TaskOutcome::Failed`'s note) — and nothing that could hold a message
/// body, a patch, command output, inherited background, or a credential.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskSummary {
    pub root_chat_id: String,
    pub task_id: String,
    pub title: String,
    pub source: TaskSource,
    pub created_by: TaskCreator,
    pub access: TaskAccess,
    pub managed: bool,
    pub revision: u32,
    pub attempt: u32,
    pub phase: TaskPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_for: Option<TaskWaitReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub archived: bool,
    pub inbox: TaskInboxDigest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<TaskOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<TaskReview>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_id: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_seed() -> TaskSeed {
        TaskSeed {
            title: "Search box placement".into(),
            source: TaskSource::Task {
                task_id: "peer-1".into(),
            },
            source_revision: 3,
            created_by: TaskCreator::User,
            access: TaskAccess::Investigation,
            managed: false,
            objective: "Compare search box placements".into(),
            criteria: vec!["Both options are tried".into()],
            depends_on: vec!["peer-2".into()],
        }
    }

    fn sample_task() -> ChatTask {
        let mut task = ChatTask::new("root-1".into(), "task-1".into(), sample_seed());
        task.inbox.push(TaskInput {
            input_id: "input-1".into(),
            state: TaskInputState::Delivered,
            applied_in_run: None,
        });
        task.inbox.push(TaskInput {
            input_id: "input-2".into(),
            state: TaskInputState::Processed,
            applied_in_run: Some("run-1".into()),
        });
        task
    }

    /// The record's wire shape is camelCase throughout — every top-level
    /// key, the tagged enums, and the flattened input state — and a
    /// round-trip preserves the record exactly.
    #[test]
    fn chat_task_round_trips_through_camel_case_json() {
        let task = sample_task();
        let value = serde_json::to_value(&task).unwrap();
        let object = value.as_object().unwrap();
        assert!(
            object.keys().all(|key| !key.contains('_')),
            "snake_case key leaked: {object:?}"
        );
        assert_eq!(object["rootChatId"], "root-1");
        assert_eq!(object["sourceRevision"], 3);
        assert_eq!(object["source"]["kind"], "task");
        assert_eq!(object["source"]["taskId"], "peer-1");
        assert_eq!(object["createdBy"], "user");
        assert_eq!(object["phase"], "idle");

        let round: ChatTask = serde_json::from_value(value).unwrap();
        assert_eq!(round, task);
    }

    /// A processed input serializes flattened into its entry, and the
    /// inbox digest counts by state.
    #[test]
    fn inbox_states_flatten_and_digest_counts_by_state() {
        let task = sample_task();
        let value = serde_json::to_value(&task).unwrap();
        let first = &value["inbox"][0];
        assert_eq!(first["inputId"], "input-1");
        assert_eq!(first["state"], "delivered");
        let second = &value["inbox"][1];
        assert_eq!(second["state"], "processed");
        assert_eq!(second["appliedInRun"], "run-1");

        let digest = TaskInboxDigest::of(&task.inbox);
        assert_eq!(
            digest,
            TaskInboxDigest {
                pending: 0,
                delivered: 1,
                processed: 1,
            }
        );
        assert_eq!(task.unprocessed_inputs(), 1);
    }
}
