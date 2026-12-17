//! The main agent's dispatch surface (dynamic-orchestration task 28,
//! §3.5 — REQ-04/06/07/08; AC-04, AC-06, AC-08, AC-09, AC-12): the five
//! tools an ordinary main Turn mounts — view the managed summaries,
//! create a managed task, supplement one, adjust its requirements, and
//! stop one — each going through the SAME service functions the user's
//! RPC commands call.
//!
//! What the surface is and is not:
//!
//! - **Managed material only.** The view publishes the managed tasks'
//!   summaries alone (§3.5: 主 Agent 只接收已公开的受管摘要) — an
//!   independent discussion never appears in it, and every targeting tool
//!   refuses a record the main agent does not manage. The user's own
//!   conversations stay theirs; sharing one is the user's explicit act.
//! - **A dispatched task is born managed.** Main-agent creator, the
//!   development ceiling, the objective and criteria as its contract —
//!   REQ-04: 主 Agent 主动分发的任务从建立时起归它管理. Its writes still
//!   land through the write guard behind the real permission gate, and
//!   its finish parks at the check like any managed task.
//! - **No creation power anywhere else.** A task run mounts none of this
//!   (the investigation gate refuses anything outside its read-only set,
//!   and the tools are not mounted for a task or a child at all): an
//!   executor that finds extra work returns it as a suggestion in its
//!   reply, and the main agent decides (§3.2; REQ-08).
//! - **Not a workflow.** The surface mounts on an ordinary main Turn
//!   only — never beside the `Workflow` tool, never on a workflow result
//!   report, a goal continuation, a routine run, Plan or Provider Mode
//!   ([`mounts`] is the one predicate the real assembly and the Context
//!   preview both read) — and a dispatched task's own runs mount no
//!   workflow either, so ordinary dispatch cannot self-start scripted
//!   work (AC-12). Merely mentioning Workflow, or quoting the old marker
//!   text, mounts nothing: authorization stays with
//!   `RunRequest::workflow_requested`.
//! - **The user wins.** Every targeting tool validates the revision the
//!   model saw, so an arrangement built on stale requirements is refused
//!   once the user added their own. A task the user stopped directly
//!   takes no run from anything the surface queued afterwards — the
//!   driver drops the turn, the record stays stopped, and only the
//!   user's explicit continue lifts it.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use futures::future::BoxFuture;
use holt_core::agent::types::{AgentTool, AgentToolResult, AgentToolUpdateCallback};
use holt_core::ai::types::{BlockContent, TextContent};
use holt_proto::{PendingMessage, TaskAccess, TaskCreator, TaskPhase, TaskSummary, TaskWaitReason};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::agent::AgentRuntime;
use crate::orchestration::conflicts::ConflictDetail;
use crate::orchestration::driver::TaskTurnRequest;
use crate::orchestration::evidence::EvidenceStore;
use crate::orchestration::runtime::TaskRunParams;
use crate::orchestration::snapshot::SourcedTaskSpec;
use crate::orchestration::store::{ToolReceiptRecord, payload_fingerprint};
use crate::orchestration::writes::Writer;

/// The dispatch surface's tool names, and the list the mount condition and
/// the tests both read.
pub(crate) const LIST_TOOL: &str = "list_tasks";
pub(crate) const CREATE_TOOL: &str = "create_task";
pub(crate) const SUPPLEMENT_TOOL: &str = "supplement_task";
pub(crate) const ADJUST_TOOL: &str = "adjust_task";
pub(crate) const STOP_TOOL: &str = "stop_task";
pub(crate) const OVERALL_CHECK_TOOL: &str = "request_overall_check";

/// The five names, in prompt order — the mount condition's own test reads
/// it to sweep the refusals over the whole surface.
#[cfg(test)]
pub(crate) const TOOL_NAMES: [&str; 6] = [
    LIST_TOOL,
    CREATE_TOOL,
    SUPPLEMENT_TOOL,
    ADJUST_TOOL,
    STOP_TOOL,
    OVERALL_CHECK_TOOL,
];

/// Whether an ordinary main Turn mounts the dispatch surface (§3.5: 现有
/// 显式 /workflow、报告、Goal、Plan、Provider 和 Routine 不自动获得这组
/// 调度工具). `item` is the queue item behind the run — the executing one,
/// or the head the queue runs next (`None` on an empty queue, where the
/// next thing that would run is the chat's own ordinary send). The caller
/// reads the routine marker beside the mode snapshot; the mount point
/// itself (`assemble_main_context`) already decides main-chat-only — a
/// child and a task run never reach the arm.
pub(crate) fn mounts(
    item: Option<&PendingMessage>,
    workflow_requested: bool,
    plan_mode: bool,
    provider_mode: bool,
    routine_run: bool,
) -> bool {
    if plan_mode || provider_mode || workflow_requested || routine_run {
        return false;
    }
    match item {
        // An engine-submitted row never carries the surface: a workflow
        // result report and a goal continuation are the model acting on
        // the engine's word, and dispatch follows the user's (§3.5). A
        // manual compaction is not a Turn at all.
        Some(item) => {
            matches!(
                item.kind,
                holt_proto::PendingKind::Ordinary | holt_proto::PendingKind::Skill
            ) && !item.goal_continuation
                && item.workflow_result.is_none()
        }
        // An empty queue previews the chat's own next send: ordinary.
        None => true,
    }
}

/// What one main Turn's dispatch tools are bound to: the owning main chat
/// and the model pieces the dispatched task's runs ride — the turn's own
/// resolution, the way a development run opened from a discussion queues
/// under its asking run's pieces. The Context preview binds the same shape
/// with a placeholder key; it never executes a tool.
#[derive(Clone)]
pub(crate) struct DispatchHandle {
    pub(crate) runtime: Arc<AgentRuntime>,
    /// The main chat that owns every task this surface touches.
    pub(crate) root_chat_id: String,
    pub(crate) params: TaskRunParams,
}

/// One task's identity and where its work went — the shape every tool
/// result carries back (工具结果包含任务身份和去向).
fn identity(record: &holt_proto::ChatTask) -> serde_json::Value {
    json!({
        "taskId": record.task_id,
        "title": record.title,
        "revision": record.revision,
        "phase": record.phase,
        "waitingFor": record.waiting_for,
    })
}

fn text_result(text: String, details: serde_json::Value) -> Result<AgentToolResult, String> {
    Ok(AgentToolResult {
        content: vec![BlockContent::Text(TextContent {
            text,
            ..Default::default()
        })],
        details,
        ..Default::default()
    })
}

/// The per-inbox requestId when a dispatch tool writes an inbox entry:
/// namespaced by tool action so a caller reusing the same raw tool_call_id
/// across two different actions never collides in `frame.receipts`.
fn inbox_request_id(request_id: &str, action: &str) -> String {
    format!("dispatch-{action}-{request_id}")
}

fn require_request_id<'a>(request_id: &'a str, action: &str) -> Result<&'a str, String> {
    let trimmed = request_id.trim();
    if trimmed.is_empty() {
        return Err(format!("{action} requires a non-empty request id"));
    }
    Ok(trimmed)
}

fn create_fingerprint(
    objective: &str,
    criteria: &[String],
    source_task_id: Option<&str>,
    depends_on: &[String],
) -> String {
    let payload = json!({
        "objective": objective,
        "criteria": criteria,
        "sourceTaskId": source_task_id,
        "dependsOn": depends_on,
    })
    .to_string();
    payload_fingerprint(&payload)
}

fn supplement_fingerprint(task_id: &str, target_revision: u32, payload: &str) -> String {
    let raw = json!({
        "taskId": task_id,
        "targetRevision": target_revision,
        "payload": payload,
    })
    .to_string();
    payload_fingerprint(&raw)
}

fn adjust_fingerprint(
    task_id: &str,
    target_revision: u32,
    objective: &str,
    criteria: &[String],
) -> String {
    let raw = json!({
        "taskId": task_id,
        "targetRevision": target_revision,
        "objective": objective,
        "criteria": criteria,
    })
    .to_string();
    payload_fingerprint(&raw)
}

fn stop_fingerprint(task_id: &str, target_revision: u32) -> String {
    let raw = json!({
        "taskId": task_id,
        "targetRevision": target_revision,
    })
    .to_string();
    payload_fingerprint(&raw)
}

/// Outcome of one mutating dispatch tool invocation: the task record,
/// whether this call replayed an earlier deduplicated request, where the
/// work went, and whether a `PendingCheck` rework run was queued.
#[derive(Debug, Clone)]
pub(crate) struct DispatchOutcome {
    pub(crate) task: holt_proto::ChatTask,
    pub(crate) replayed: bool,
    pub(crate) destination: String,
    pub(crate) queued_rework: bool,
}

/// One undecided write-overlap conflict surfaced on the managed view so
/// the main agent can inspect touched code/requirements, judge
/// compatibility, or escalate to the user.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VisibleConflict {
    pub(crate) conflict_id: String,
    pub(crate) path: String,
    pub(crate) region: String,
    pub(crate) waiting: bool,
    pub(crate) refused_side: String,
    pub(crate) refused_change: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) refused_diff: Option<String>,
    pub(crate) on_disk_side: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) on_disk_change: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) on_disk_diff: Option<String>,
}

/// Managed task view returned by `list_tasks`: managed summaries only,
/// each task's touched files (from evidence), and undecided overlapping
/// conflicts involving managed tasks — never unmanaged private discussions.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ManagedView {
    pub(crate) tasks: Vec<TaskSummary>,
    pub(crate) touched_files_by_task: HashMap<String, Vec<String>>,
    pub(crate) conflicts: Vec<VisibleConflict>,
}

fn format_visible_writer(
    writer: &Writer,
    managed_titles: &HashMap<String, String>,
) -> Option<String> {
    match writer {
        Writer::Task { task_id, .. } => managed_titles
            .get(task_id)
            .map(|title| format!("managed task “{title}” ({task_id})")),
        Writer::Main { .. } => Some("the main chat".to_owned()),
        Writer::Editor => Some("the editor".to_owned()),
        Writer::Subagent { .. } => None,
    }
}

fn writer_is_managed(writer: &Writer, managed_ids: &HashSet<String>) -> bool {
    matches!(writer, Writer::Task { task_id, .. } if managed_ids.contains(task_id))
}

fn visible_conflict(
    detail: &ConflictDetail,
    managed_ids: &HashSet<String>,
    managed_titles: &HashMap<String, String>,
) -> Option<VisibleConflict> {
    let conflict = &detail.conflict;
    let mine_managed = writer_is_managed(&conflict.mine.writer, managed_ids);
    let theirs_managed = conflict
        .theirs
        .as_ref()
        .is_some_and(|side| writer_is_managed(&side.writer, managed_ids));
    // Never surface private/unmanaged task writes if no managed task is involved;
    // and never leak an unmanaged task's write intent as `refusedSide`.
    let refused_side = format_visible_writer(&conflict.mine.writer, managed_titles)?;
    if !mine_managed && !theirs_managed {
        return None;
    }
    let (on_disk_side, on_disk_change) = match &conflict.theirs {
        Some(side) => match format_visible_writer(&side.writer, managed_titles) {
            Some(label) => (label, Some(side.change.clone())),
            // Managed task conflicted with an unmanaged discussion: keep the
            // managed conflict visible without leaking the unmanaged task id.
            None => (
                "another workspace change (outside managed tasks)".to_owned(),
                None,
            ),
        },
        None => ("a change outside this app".to_owned(), None),
    };
    Some(VisibleConflict {
        conflict_id: conflict.id.clone(),
        path: conflict.path.display().to_string(),
        region: conflict.region.display(),
        waiting: detail.waiting,
        refused_side,
        refused_change: conflict.mine.change.clone(),
        refused_diff: detail.refused_diff.clone(),
        on_disk_side,
        on_disk_change,
        on_disk_diff: detail.disk_diff.clone(),
    })
}

/// Build the managed task view for `root_chat_id`: managed summaries,
/// files touched by each managed task, and undecided overlapping conflicts.
pub(crate) fn managed_view(
    runtime: &AgentRuntime,
    root_chat_id: &str,
) -> Result<ManagedView, String> {
    let collection = runtime
        .task_collection(root_chat_id)
        .map_err(|error| error.to_string())?;
    let managed_records: Vec<holt_proto::ChatTask> = collection
        .snapshot()
        .tasks
        .into_iter()
        .filter(|task| task.managed)
        .collect();
    let managed_ids: HashSet<String> = managed_records
        .iter()
        .map(|task| task.task_id.clone())
        .collect();
    let managed_titles: HashMap<String, String> = managed_records
        .iter()
        .map(|task| (task.task_id.clone(), task.title.clone()))
        .collect();

    let mut touched_files_by_task = HashMap::new();
    if !managed_records.is_empty()
        && let Ok(store) = EvidenceStore::open(&runtime.data_dir, root_chat_id)
    {
        for task in &managed_records {
            let paths: BTreeSet<String> = store
                .ops(&format!("task-{}", task.task_id))
                .into_iter()
                .flat_map(|op| op.files)
                .map(|file| file.path.display().to_string())
                .collect();
            if !paths.is_empty() {
                touched_files_by_task.insert(task.task_id.clone(), paths.into_iter().collect());
            }
        }
    }

    let conflicts = runtime
        .conflict_ledger(root_chat_id)
        .map(|ledger| {
            ledger
                .undecided_details()
                .into_iter()
                .filter_map(|detail| visible_conflict(&detail, &managed_ids, &managed_titles))
                .collect()
        })
        .unwrap_or_default();

    let tasks = managed_records
        .iter()
        .map(holt_proto::ChatTask::summary)
        .collect();
    Ok(ManagedView {
        tasks,
        touched_files_by_task,
        conflicts,
    })
}

/// The caller's view must still be current: an arrangement built on
/// requirements the user has since replaced is refused before anything
/// moves. The model is told to re-read the task.
fn require_current_revision(
    record: &holt_proto::ChatTask,
    target_revision: u32,
) -> Result<(), String> {
    if record.revision != target_revision {
        return Err(format!(
            "task {} is at revision {}, not {target_revision}: the requirements changed since \
             you read them. Call {} and re-decide from what you find.",
            record.task_id, record.revision, LIST_TOOL
        ));
    }
    Ok(())
}

/// The managed check every targeting tool runs: a record the main agent
/// does not manage is not its to touch — an independent discussion is the
/// user's, and its id never reaches this surface through the view.
fn require_managed(record: &holt_proto::ChatTask, action: &str) -> Result<(), String> {
    if !record.managed {
        return Err(format!(
            "task {} is not managed: {} applies to tasks the main agent coordinates only",
            record.task_id, action
        ));
    }
    Ok(())
}

/// The create parameters (§3.5: 创建参数包含目标、验收条件、可选来源和
/// 等待的平级任务 ID).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateTaskInput {
    pub objective: String,
    #[serde(default)]
    pub acceptance_criteria: Vec<String>,
    /// Optional source: a same-root task to inherit the conversation of.
    /// Absent, the task is cut from the main chat's own context. A source
    /// the main agent cannot see — an unmanaged discussion included — is
    /// refused, and so is any id that is not one of this root's tasks.
    #[serde(default)]
    pub source_task_id: Option<String>,
    /// Same-root tasks whose work must pass before this one runs. The
    /// store validates the edges (same-root, visible, no self-edge,
    /// repeat, or cycle) exactly as a user creation's would.
    #[serde(default)]
    pub depends_on: Vec<String>,
}

fn describe_destination(
    record: &holt_proto::ChatTask,
    all_tasks: &[holt_proto::ChatTask],
    action: &str,
) -> String {
    let unmet =
        crate::orchestration::dependencies::unmet_prerequisite(all_tasks, &record.depends_on);
    match record.phase {
        TaskPhase::Waiting => match (&record.waiting_for, &unmet) {
            (Some(TaskWaitReason::Prerequisite { task_id }), _) | (_, Some(task_id)) => format!(
                "waiting for prerequisite task {task_id} to pass before running"
            ),
            (Some(TaskWaitReason::Conflict), _) => {
                "frozen on an overlapping file conflict awaiting user ruling".to_owned()
            }
            (Some(TaskWaitReason::User), _) => {
                "frozen awaiting user clarification or decision".to_owned()
            }
            (Some(TaskWaitReason::Approval), _) => {
                "waiting for user approval before continuing".to_owned()
            }
            (Some(TaskWaitReason::Question { card_id }), _) => {
                format!("waiting for the user's answer to question {card_id}")
            }
            (Some(TaskWaitReason::File { path }), _) => {
                format!("waiting for workspace write lock on {path}")
            }
            (Some(TaskWaitReason::Slot), None) | (None, None) => {
                "queued: runs as soon as an execution slot is free".to_owned()
            }
        },
        TaskPhase::Running => {
            "running now; queued input absorbs at the next tool round or follow-up turn".to_owned()
        }
        TaskPhase::Reworking => {
            "queued for rework; applies the requirement in its rework run and reports back".to_owned()
        }
        TaskPhase::PendingCheck => {
            "waiting at check for review or acceptance".to_owned()
        }
        TaskPhase::Reviewing => "under review".to_owned(),
        TaskPhase::Idle => match action {
            "adjust" => format!(
                "updated to revision {}; stays idle until an instruction or continue",
                record.revision
            ),
            _ => "delivered to its inbox while idle (awaiting run)".to_owned(),
        },
        TaskPhase::Stopped => {
            "stopped: written work kept and nothing restarts without an explicit continue".to_owned()
        }
        TaskPhase::Passed => {
            "already passed (terminal); queued input stays in its inbox awaiting an explicit continue"
                .to_owned()
        }
        TaskPhase::Failed | TaskPhase::Interrupted => format!(
            "at rest ({:?}); queued input awaits an explicit continue before resuming",
            record.phase
        ),
        TaskPhase::Stopping => {
            "stopping: waiting for its running turn to settle before stopping".to_owned()
        }
    }
}

fn find_task(
    collection: &crate::orchestration::store::TaskCollection,
    task_id: &str,
) -> Result<holt_proto::ChatTask, String> {
    collection
        .snapshot()
        .tasks
        .into_iter()
        .find(|task| task.task_id == task_id)
        .ok_or_else(|| format!("task {task_id} is not registered in this collection"))
}

fn find_managed_at_revision(
    collection: &crate::orchestration::store::TaskCollection,
    task_id: &str,
    target_revision: u32,
    action: &str,
) -> Result<holt_proto::ChatTask, String> {
    let record = find_task(collection, task_id)?;
    require_managed(&record, action)?;
    require_current_revision(&record, target_revision)?;
    Ok(record)
}

/// Create a managed task on the main agent's behalf — the same services
/// the user's `CreateChatTask` composes: source admission first, frozen
/// background capture, managed task creation (`MainAgent`, `Development`),
/// and deduplicated first delivery, plus `(request_id, "create")` receipt.
pub(crate) async fn create_managed_task(
    handle: &DispatchHandle,
    request_id: &str,
    input: &CreateTaskInput,
) -> Result<DispatchOutcome, String> {
    let request_id = require_request_id(request_id, CREATE_TOOL)?;
    let runtime = &handle.runtime;
    let root_chat_id = handle.root_chat_id.as_str();
    let collection = runtime
        .task_collection(root_chat_id)
        .map_err(|error| error.to_string())?;
    let objective = input.objective.trim().to_owned();
    if objective.is_empty() {
        return Err(format!(
            "{CREATE_TOOL} needs an objective; when the user's ask is ambiguous, ask them \
             instead of dispatching"
        ));
    }
    let criteria: Vec<String> = input
        .acceptance_criteria
        .iter()
        .map(|criterion| criterion.trim().to_owned())
        .filter(|criterion| !criterion.is_empty())
        .collect();
    let source_task_id = input
        .source_task_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty());
    let fp = create_fingerprint(&objective, &criteria, source_task_id, &input.depends_on);
    if let Some(receipt) = collection.tool_receipt(request_id, "create") {
        if receipt.fingerprint != fp {
            return Err(format!(
                "request {request_id} ({CREATE_TOOL}) was already answered with different \
                 arguments; its original dispatch stands"
            ));
        }
        let record = find_task(&collection, &receipt.task_id)?;
        let snapshot = collection.snapshot();
        let destination = receipt
            .destination
            .unwrap_or_else(|| describe_destination(&record, &snapshot.tasks, "create"));
        return Ok(DispatchOutcome {
            task: record,
            replayed: true,
            destination,
            queued_rework: false,
        });
    }
    let instruction = dispatch_instruction(&objective, &criteria);
    let inbox_req_id = inbox_request_id(request_id, "create");
    if let Some(receipt) = collection.receipt(&inbox_req_id) {
        if receipt.fingerprint != payload_fingerprint(&instruction) {
            return Err(format!(
                "request {request_id} was already answered with a different task; its original \
                 dispatch stands"
            ));
        }
        let record = find_task(&collection, &receipt.task_id)?;
        let snapshot = collection.snapshot();
        let destination = describe_destination(&record, &snapshot.tasks, "create");
        return Ok(DispatchOutcome {
            task: record,
            replayed: true,
            destination,
            queued_rework: false,
        });
    }

    let source_kind = match source_task_id {
        None => holt_proto::TaskSource::Root,
        Some(task_id) => holt_proto::TaskSource::Task {
            task_id: task_id.to_owned(),
        },
    };
    let admitted_source = crate::orchestration::snapshot::admit_task_source(
        &collection,
        TaskCreator::MainAgent,
        &source_kind,
    )
    .map_err(|error| error.to_string())?;
    let task = crate::orchestration::snapshot::create_and_deliver_sourced_task(
        runtime,
        root_chat_id,
        &inbox_req_id,
        SourcedTaskSpec {
            title: bounded_title(&objective),
            objective,
            criteria,
            opening_message: instruction,
            created_by: TaskCreator::MainAgent,
            access: TaskAccess::Development,
            managed: true,
            depends_on: input.depends_on.clone(),
        },
        admitted_source.as_ref(),
        handle.params.clone(),
    )
    .await?;
    let snapshot = collection.snapshot();
    let destination = describe_destination(&task, &snapshot.tasks, "create");
    collection
        .record_tool_receipt(ToolReceiptRecord {
            request_id: request_id.to_owned(),
            action: "create".to_owned(),
            fingerprint: fp,
            task_id: task.task_id.clone(),
            outcome_phase: task.phase,
            outcome_revision: task.revision,
            destination: Some(destination.clone()),
        })
        .map_err(|error| error.to_string())?;
    Ok(DispatchOutcome {
        task,
        replayed: false,
        destination,
        queued_rework: false,
    })
}

/// Deliver a supplement to a managed task — sharing `inbox::send_supplement`
/// with user RPC `Send`, deduplicated by `(request_id, "supplement")`.
pub(crate) async fn supplement_managed_task(
    handle: &DispatchHandle,
    request_id: &str,
    task_id: &str,
    target_revision: u32,
    payload: &str,
) -> Result<DispatchOutcome, String> {
    let request_id = require_request_id(request_id, SUPPLEMENT_TOOL)?;
    let payload = payload.trim();
    if payload.is_empty() {
        return Err(format!("{SUPPLEMENT_TOOL} needs a non-empty payload"));
    }
    let runtime = &handle.runtime;
    let collection = runtime
        .task_collection(&handle.root_chat_id)
        .map_err(|error| error.to_string())?;
    let fp = supplement_fingerprint(task_id, target_revision, payload);
    if let Some(receipt) = collection.tool_receipt(request_id, "supplement") {
        if receipt.fingerprint != fp {
            return Err(format!(
                "request {request_id} ({SUPPLEMENT_TOOL}) was already answered with different \
                 arguments; its original delivery stands"
            ));
        }
        let record = find_task(&collection, &receipt.task_id)?;
        let snapshot = collection.snapshot();
        let destination = receipt
            .destination
            .unwrap_or_else(|| describe_destination(&record, &snapshot.tasks, "supplement"));
        return Ok(DispatchOutcome {
            task: record,
            replayed: true,
            destination,
            queued_rework: false,
        });
    }
    let inbox_req_id = inbox_request_id(request_id, "supplement");
    if let Some(receipt) = collection.receipt(&inbox_req_id) {
        if receipt.task_id != task_id || receipt.fingerprint != payload_fingerprint(payload) {
            return Err(format!(
                "request {request_id} was already answered for another delivery"
            ));
        }
        let record = find_task(&collection, &receipt.task_id)?;
        let snapshot = collection.snapshot();
        let destination = describe_destination(&record, &snapshot.tasks, "supplement");
        return Ok(DispatchOutcome {
            task: record,
            replayed: true,
            destination,
            queued_rework: false,
        });
    }

    let _checked =
        find_managed_at_revision(&collection, task_id, target_revision, SUPPLEMENT_TOOL)?;
    let outcome = crate::orchestration::inbox::send_supplement(
        runtime,
        &handle.root_chat_id,
        task_id,
        &inbox_req_id,
        payload,
        handle.params.clone(),
    )
    .await?;
    let snapshot = collection.snapshot();
    let destination = describe_destination(&outcome.task, &snapshot.tasks, "supplement");
    collection
        .record_tool_receipt(ToolReceiptRecord {
            request_id: request_id.to_owned(),
            action: "supplement".to_owned(),
            fingerprint: fp,
            task_id: outcome.task.task_id.clone(),
            outcome_phase: outcome.task.phase,
            outcome_revision: outcome.task.revision,
            destination: Some(destination.clone()),
        })
        .map_err(|error| error.to_string())?;
    Ok(DispatchOutcome {
        task: outcome.task,
        replayed: false,
        destination,
        queued_rework: outcome.queued_rework,
    })
}

/// Adjust a managed task's requirements, deduplicated by `(request_id, "adjust")`.
/// Increments revision, resets rework count, voids old reviews, and re-queues
/// a run when the task was waiting at `PendingCheck` or `Reviewing`.
pub(crate) fn adjust_managed_task(
    handle: &DispatchHandle,
    request_id: &str,
    task_id: &str,
    target_revision: u32,
    objective: &str,
    criteria: Vec<String>,
) -> Result<DispatchOutcome, String> {
    let request_id = require_request_id(request_id, ADJUST_TOOL)?;
    let objective = objective.trim().to_owned();
    if objective.is_empty() {
        return Err(format!("{ADJUST_TOOL} needs an objective"));
    }
    let criteria: Vec<String> = criteria
        .into_iter()
        .map(|criterion| criterion.trim().to_owned())
        .filter(|criterion| !criterion.is_empty())
        .collect();
    let collection = handle
        .runtime
        .task_collection(&handle.root_chat_id)
        .map_err(|error| error.to_string())?;
    let fp = adjust_fingerprint(task_id, target_revision, &objective, &criteria);
    if let Some(receipt) = collection.tool_receipt(request_id, "adjust") {
        if receipt.fingerprint != fp {
            return Err(format!(
                "request {request_id} ({ADJUST_TOOL}) was already answered with different \
                 arguments; its original adjustment stands"
            ));
        }
        let record = find_task(&collection, &receipt.task_id)?;
        let snapshot = collection.snapshot();
        let destination = receipt
            .destination
            .unwrap_or_else(|| describe_destination(&record, &snapshot.tasks, "adjust"));
        return Ok(DispatchOutcome {
            task: record,
            replayed: true,
            destination,
            queued_rework: false,
        });
    }

    let record = find_managed_at_revision(&collection, task_id, target_revision, ADJUST_TOOL)?;
    let requeued_from_check =
        matches!(record.phase, TaskPhase::PendingCheck | TaskPhase::Reviewing);
    if requeued_from_check {
        crate::orchestration::review::cancel_review(&handle.runtime, task_id);
    }
    let updated = collection
        .apply_task_action(
            task_id,
            crate::orchestration::model::TaskAction::ReviseObjective {
                objective: objective.clone(),
                criteria: criteria.clone(),
            },
        )
        .map_err(|error| error.to_string())?;
    if requeued_from_check
        && updated.phase == TaskPhase::Waiting
        && let Ok(table) = handle.runtime.task_driver(&handle.root_chat_id)
    {
        table.enqueue_turn(
            task_id,
            TaskTurnRequest {
                instruction: adjusted_instruction(updated.revision, &objective, &criteria),
                background: None,
                params: handle.params.clone(),
            },
        )?;
    }
    let snapshot = collection.snapshot();
    let destination = describe_destination(&updated, &snapshot.tasks, "adjust");
    collection
        .record_tool_receipt(ToolReceiptRecord {
            request_id: request_id.to_owned(),
            action: "adjust".to_owned(),
            fingerprint: fp,
            task_id: updated.task_id.clone(),
            outcome_phase: updated.phase,
            outcome_revision: updated.revision,
            destination: Some(destination.clone()),
        })
        .map_err(|error| error.to_string())?;
    Ok(DispatchOutcome {
        task: updated,
        replayed: false,
        destination,
        queued_rework: requeued_from_check,
    })
}

/// Stop a managed task, sharing `lifecycle::stop_task` with user RPC `Stop`
/// and deduplicating by `(request_id, "stop")`.
pub(crate) async fn stop_managed_task(
    handle: &DispatchHandle,
    request_id: &str,
    task_id: &str,
    target_revision: u32,
) -> Result<DispatchOutcome, String> {
    let request_id = require_request_id(request_id, STOP_TOOL)?;
    let collection = handle
        .runtime
        .task_collection(&handle.root_chat_id)
        .map_err(|error| error.to_string())?;
    let fp = stop_fingerprint(task_id, target_revision);
    if let Some(receipt) = collection.tool_receipt(request_id, "stop") {
        if receipt.fingerprint != fp {
            return Err(format!(
                "request {request_id} ({STOP_TOOL}) was already answered with different \
                 arguments; its original stop stands"
            ));
        }
        let record = find_task(&collection, &receipt.task_id)?;
        let snapshot = collection.snapshot();
        let destination = receipt
            .destination
            .unwrap_or_else(|| describe_destination(&record, &snapshot.tasks, "stop"));
        return Ok(DispatchOutcome {
            task: record,
            replayed: true,
            destination,
            queued_rework: false,
        });
    }

    let record = find_managed_at_revision(&collection, task_id, target_revision, STOP_TOOL)?;
    let was_at_rest = record.phase.is_at_rest();
    let stopped =
        crate::orchestration::lifecycle::stop_task(&handle.runtime, &handle.root_chat_id, task_id)
            .await?;
    let snapshot = collection.snapshot();
    let destination = if was_at_rest {
        "already stopped/at rest (unchanged): written work kept and nothing retries on its own"
            .to_owned()
    } else {
        describe_destination(&stopped, &snapshot.tasks, "stop")
    };
    collection
        .record_tool_receipt(ToolReceiptRecord {
            request_id: request_id.to_owned(),
            action: "stop".to_owned(),
            fingerprint: fp,
            task_id: stopped.task_id.clone(),
            outcome_phase: stopped.phase,
            outcome_revision: stopped.revision,
            destination: Some(destination.clone()),
        })
        .map_err(|error| error.to_string())?;
    Ok(DispatchOutcome {
        task: stopped,
        replayed: false,
        destination,
        queued_rework: false,
    })
}

fn adjusted_instruction(revision: u32, objective: &str, criteria: &[String]) -> String {
    let mut text = format!(
        "The requirements for this task were adjusted (revision {revision}). Continue under \
         this updated contract.\n\nObjective: {}\n",
        objective.trim()
    );
    if !criteria.is_empty() {
        text.push_str("Acceptance criteria:\n");
        for criterion in criteria {
            text.push_str(&format!("- {}\n", criterion.trim()));
        }
    }
    text.push_str(
        "Supersede any obsolete expectations from the prior revision, verify cleanly, and report \
         what changed and what remains.",
    );
    text
}

/// The dispatched task's opening instruction: the objective and its
/// criteria, framed as what they are. Blank lines are dropped, so a
/// sparse caller cannot compose a hollow list. Public for the integration
/// suites, which route a scripted run by the exact prompt it opens with.
pub fn dispatch_instruction(objective: &str, criteria: &[String]) -> String {
    let mut text = format!(
        "The main agent dispatched this task on the user's behalf.\n\nObjective: {}\n",
        objective.trim()
    );
    let criteria: Vec<&str> = criteria
        .iter()
        .map(|criterion| criterion.trim())
        .filter(|criterion| !criterion.is_empty())
        .collect();
    if !criteria.is_empty() {
        text.push_str("Acceptance criteria:\n");
        for criterion in criteria {
            text.push_str(&format!("- {criterion}\n"));
        }
    }
    text.push_str(
        "These are the contract; begin now. When finished, say plainly what was changed, \
         how it was verified, and what is left.",
    );
    text
}

/// The five tools, bound to one handle.
pub(crate) fn dispatch_tools(handle: DispatchHandle) -> Vec<AgentTool> {
    vec![
        list_tool(handle.clone()),
        create_tool(handle.clone()),
        supplement_tool(handle.clone()),
        adjust_tool(handle.clone()),
        stop_tool(handle.clone()),
        overall_check_tool(handle),
    ]
}

/// `request_overall_check`: run the shared overall-check service against the
/// current managed task set (task 38). The user's request and this tool go
/// through the same frozen report service; no automatic check runs without
/// one of them.
fn overall_check_tool(handle: DispatchHandle) -> AgentTool {
    AgentTool {
        name: OVERALL_CHECK_TOOL.into(),
        label: "Overall Check".into(),
        description: "Run one overall check over the managed tasks under this chat: freezes the current task set, revisions, and evidence references, and reports which items are verified, still running, stale, or missing evidence. It never treats one passing task as verification of the combination and never starts an overall check on its own.".into(),
        parameters: json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        }),
        constrained_sampling: None,
        prepare_arguments: None,
        execution_mode: None,
        execute: Arc::new(
            move |tool_call_id: &str,
                  _params: &serde_json::Value,
                  signal: Option<&CancellationToken>,
                  _on_update: Option<&AgentToolUpdateCallback>| {
                let handle = handle.clone();
                let result = if signal.is_some_and(CancellationToken::is_cancelled) {
                    Err(format!("{OVERALL_CHECK_TOOL} cancelled"))
                } else {
                    handle
                        .runtime
                        .task_collection(&handle.root_chat_id)
                        .map_err(|error| error.to_string())
                        .and_then(|collection| {
                            crate::orchestration::review::run_overall_check(
                                &handle.runtime,
                                &collection,
                                &handle.root_chat_id,
                                tool_call_id,
                            )
                        })
                        .and_then(|report| {
                            let mut text = report.effect.clone();
                            for item in &report.overall_items {
                                text.push_str(&format!(
                                    "
- {} ({}): {:?} — {}",
                                    item.title, item.task_id, item.verdict, item.detail
                                ));
                            }
                            text_result(
                                text,
                                json!({
                                    "reportId": report.report_id,
                                    "verdict": report.verdict,
                                    "overallItems": report.overall_items,
                                }),
                            )
                        })
                };
                Box::pin(async move { result })
                    as BoxFuture<'static, Result<AgentToolResult, String>>
            },
        ),
    }
}

/// `list_tasks`: the managed summaries, peers only. The TEXT content is
/// what the model reads — the ids live there, since tool details never
/// reach the model; the same records ride `details` for the UI.
fn list_tool(handle: DispatchHandle) -> AgentTool {
    AgentTool {
        name: LIST_TOOL.into(),
        label: "List Tasks".into(),
        description: "List the tasks you coordinate under this chat — managed tasks only, \
each with its id, title, state, what it waits for, its published contract (objective and \
acceptance criteria), files it has touched, and any undecided overlapping file conflicts. \
Independent discussions the user opened are NOT listed: what they hold is theirs. Read this \
before you dispatch, supplement, adjust, or stop, so you act on the current revision, spot \
overlapping edits early, and escalate unconfirmed conflicts to the user instead of overwriting."
            .into(),
        parameters: json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        }),
        constrained_sampling: None,
        prepare_arguments: None,
        execution_mode: None,
        execute: Arc::new(
            move |_tool_call_id: &str,
                  _params: &serde_json::Value,
                  signal: Option<&CancellationToken>,
                  _on_update: Option<&AgentToolUpdateCallback>| {
                let handle = handle.clone();
                let result = if signal.is_some_and(CancellationToken::is_cancelled) {
                    Err(format!("{LIST_TOOL} cancelled"))
                } else {
                    managed_view(&handle.runtime, &handle.root_chat_id).and_then(|view| {
                        text_result(
                            summaries_listing(&view),
                            json!({
                                "tasks": view.tasks,
                                "touchedFilesByTask": view.touched_files_by_task,
                                "conflicts": view.conflicts,
                            }),
                        )
                    })
                };
                Box::pin(async move { result })
                    as BoxFuture<'static, Result<AgentToolResult, String>>
            },
        ),
    }
}

/// The model-readable listing of managed tasks, touched files, and
/// undecided overlapping conflicts.
fn summaries_listing(view: &ManagedView) -> String {
    if view.tasks.is_empty() && view.conflicts.is_empty() {
        return "No managed tasks under this chat.".to_owned();
    }
    let mut text = if view.tasks.is_empty() {
        "No managed tasks under this chat.\n".to_owned()
    } else {
        format!("{} managed task(s) under this chat:\n", view.tasks.len())
    };
    for summary in &view.tasks {
        let phase = serde_json::to_value(summary.phase)
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_else(|| format!("{:?}", summary.phase));
        text.push_str(&format!(
            "\n- “{}” (id: {}) — {phase}, revision {}, attempt {}\n",
            summary.title, summary.task_id, summary.revision, summary.attempt
        ));
        if let Some(reason) = &summary.waiting_for {
            text.push_str(&format!("  waiting for: {reason:?}\n"));
        }
        if let Some(managed) = &summary.managed_summary {
            text.push_str(&format!("  objective: {}\n", managed.objective));
            for criterion in &managed.criteria {
                text.push_str(&format!("  criterion: {criterion}\n"));
            }
        }
        if let Some(files) = view.touched_files_by_task.get(&summary.task_id) {
            text.push_str(&format!("  touched files: {}\n", files.join(", ")));
        }
    }
    if !view.conflicts.is_empty() {
        text.push_str(&format!(
            "\n{} undecided overlapping change conflict(s) (judge whether the two requirements \
             are compatible; if you cannot confirm compatibility, freeze/leave undecided and ask \
             the user):\n",
            view.conflicts.len()
        ));
        for conflict in &view.conflicts {
            let status = if conflict.waiting {
                "frozen waiting for user ruling"
            } else {
                "recorded overlap (undecided)"
            };
            text.push_str(&format!(
                "\n- conflict {} on {} ({}) — {status}\n",
                conflict.conflict_id, conflict.path, conflict.region
            ));
            text.push_str(&format!(
                "  refused side ({}): {}\n",
                conflict.refused_side, conflict.refused_change
            ));
            if let Some(diff) = &conflict.refused_diff {
                text.push_str(&format!("  refused diff:\n{diff}\n"));
            }
            text.push_str(&format!("  on-disk side: {}\n", conflict.on_disk_side));
            if let Some(change) = &conflict.on_disk_change {
                text.push_str(&format!("  on-disk intent: {change}\n"));
            }
            if let Some(diff) = &conflict.on_disk_diff {
                text.push_str(&format!("  on-disk diff:\n{diff}\n"));
            }
        }
    }
    text
}

/// `create_task`: dispatch a managed task.
fn create_tool(handle: DispatchHandle) -> AgentTool {
    AgentTool {
        name: CREATE_TOOL.into(),
        label: "Create Task".into(),
        description: "Dispatch a managed task that runs in the background on this chat's \
working directory: it is created managed (yours to coordinate), with write and command tools \
behind the user's permission gate, and finishes at a check you or the user reviews. Pass the \
`objective` (the user's real ask, as one goal), `acceptanceCriteria` (each checkable), an \
optional `sourceTaskId` (a managed task of this chat to inherit the conversation of — its own \
work only, cut at creation), and optional `dependsOn` (same-root task ids whose work must pass \
before this one runs). Dispatch work that is substantial and can run on its own; do small work \
yourself. Before dispatching anything that could edit files another task is editing, judge \
whether the requirements are compatible — if you cannot, ask the user instead of dispatching. \
When the user's ask is ambiguous, ask them; do not dispatch a guess. An executor's suggestion \
is never a dispatch by itself — you decide from the user's goal."
            .into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "objective": {
                    "type": "string",
                    "maxLength": 2000,
                    "description": "What the task is to do, as one objective"
                },
                "acceptanceCriteria": {
                    "type": "array",
                    "items": { "type": "string", "maxLength": 500 },
                    "maxItems": 12,
                    "description": "How the work is judged done, each one checkable"
                },
                "sourceTaskId": {
                    "type": "string",
                    "maxLength": 64,
                    "description": "Optional: a managed task of this chat whose conversation the new task inherits"
                },
                "dependsOn": {
                    "type": "array",
                    "items": { "type": "string", "maxLength": 64 },
                    "maxItems": 8,
                    "description": "Same-root task ids whose work must pass before this task runs"
                }
            },
            "required": ["objective"],
            "additionalProperties": false
        }),
        constrained_sampling: None,
        prepare_arguments: None,
        execution_mode: None,
        execute: Arc::new(
            move |tool_call_id: &str,
                  params: &serde_json::Value,
                  signal: Option<&CancellationToken>,
                  _on_update: Option<&AgentToolUpdateCallback>| {
                let handle = handle.clone();
                let tool_call_id = tool_call_id.to_owned();
                let params = params.clone();
                let cancelled = signal.is_some_and(CancellationToken::is_cancelled);
                Box::pin(async move {
                    if cancelled {
                        return Err(format!("{CREATE_TOOL} cancelled"));
                    }
                    let input: CreateTaskInput = serde_json::from_value(params)
                        .map_err(|error| format!("invalid {CREATE_TOOL} parameters: {error}"))?;
                    let outcome = create_managed_task(&handle, &tool_call_id, &input).await?;
                    let created = !outcome.replayed;
                    let verb = if created {
                        "Dispatched"
                    } else {
                        "Already dispatched"
                    };
                    text_result(
                        format!(
                            "{verb} task “{}” (id: {}, revision: {}) — {}. It reports back when \
                             it finishes or blocks; the user can also reach it directly.",
                            outcome.task.title,
                            outcome.task.task_id,
                            outcome.task.revision,
                            outcome.destination
                        ),
                        json!({
                            "task": identity(&outcome.task),
                            "created": created,
                            "replayed": outcome.replayed,
                            "dependsOn": outcome.task.depends_on,
                            "destination": outcome.destination,
                        }),
                    )
                })
            },
        ),
    }
}

/// `supplement_task`: deliver a requirement to a managed task.
fn supplement_tool(handle: DispatchHandle) -> AgentTool {
    AgentTool {
        name: SUPPLEMENT_TOOL.into(),
        label: "Supplement Task".into(),
        description: "Deliver a new requirement to a managed task: the text is queued into its \
conversation in order and its next round (or a follow-up run) applies it — the task is never \
interrupted. Pass `taskId`, `targetRevision` (the revision you last saw for that task), and the \
`payload` (the requirement, in the user's words). A supplement that actually changes the \
contract should ride adjust_task instead, so the version and any stale conclusion move with \
it."
        .into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "taskId": {
                    "type": "string",
                    "maxLength": 64,
                    "description": "The task to supplement"
                },
                "targetRevision": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "The task's revision as you last saw it"
                },
                "payload": {
                    "type": "string",
                    "maxLength": 8000,
                    "description": "The requirement to deliver, in the user's words"
                }
            },
            "required": ["taskId", "targetRevision", "payload"],
            "additionalProperties": false
        }),
        constrained_sampling: None,
        prepare_arguments: None,
        execution_mode: None,
        execute: Arc::new(
            move |tool_call_id: &str,
                  params: &serde_json::Value,
                  signal: Option<&CancellationToken>,
                  _on_update: Option<&AgentToolUpdateCallback>| {
                let handle = handle.clone();
                let tool_call_id = tool_call_id.to_owned();
                let params = params.clone();
                let cancelled = signal.is_some_and(CancellationToken::is_cancelled);
                Box::pin(async move {
                    #[derive(Debug, Deserialize)]
                    #[serde(rename_all = "camelCase", deny_unknown_fields)]
                    struct Input {
                        task_id: String,
                        target_revision: u32,
                        payload: String,
                    }
                    if cancelled {
                        return Err(format!("{SUPPLEMENT_TOOL} cancelled"));
                    }
                    let input: Input = serde_json::from_value(params).map_err(|error| {
                        format!("invalid {SUPPLEMENT_TOOL} parameters: {error}")
                    })?;
                    let outcome = supplement_managed_task(
                        &handle,
                        &tool_call_id,
                        &input.task_id,
                        input.target_revision,
                        &input.payload,
                    )
                    .await?;
                    let verb = if outcome.replayed {
                        "Already delivered"
                    } else {
                        "Delivered"
                    };
                    text_result(
                        format!(
                            "{verb} to task “{}” (id: {}, revision: {}) — {}.",
                            outcome.task.title,
                            outcome.task.task_id,
                            outcome.task.revision,
                            outcome.destination
                        ),
                        json!({
                            "task": identity(&outcome.task),
                            "delivered": true,
                            "queuedRework": outcome.queued_rework,
                            "replayed": outcome.replayed,
                            "destination": outcome.destination,
                        }),
                    )
                })
            },
        ),
    }
}

/// `adjust_task`: revise a managed task's requirements.
fn adjust_tool(handle: DispatchHandle) -> AgentTool {
    AgentTool {
        name: ADJUST_TOOL.into(),
        label: "Adjust Task".into(),
        description: "Change a managed task's requirements: the objective and/or acceptance \
criteria are replaced, the task's version increments, and any conclusion bound to the old \
version is invalidated at once — a task waiting at its check re-queues under the new \
requirements. Pass `taskId`, `targetRevision` (the revision you last saw), and the full new \
`objective` and `acceptanceCriteria`. Use this when the user's new words change the contract \
itself; use supplement_task to hand the task a message without replacing the contract."
            .into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "taskId": {
                    "type": "string",
                    "maxLength": 64,
                    "description": "The task to adjust"
                },
                "targetRevision": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "The task's revision as you last saw it"
                },
                "objective": {
                    "type": "string",
                    "maxLength": 2000,
                    "description": "The full new objective"
                },
                "acceptanceCriteria": {
                    "type": "array",
                    "items": { "type": "string", "maxLength": 500 },
                    "maxItems": 12,
                    "description": "The full new acceptance criteria"
                }
            },
            "required": ["taskId", "targetRevision", "objective"],
            "additionalProperties": false
        }),
        constrained_sampling: None,
        prepare_arguments: None,
        execution_mode: None,
        execute: Arc::new(
            move |tool_call_id: &str,
                  params: &serde_json::Value,
                  signal: Option<&CancellationToken>,
                  _on_update: Option<&AgentToolUpdateCallback>| {
                let handle = handle.clone();
                let tool_call_id = tool_call_id.to_owned();
                let params = params.clone();
                let cancelled = signal.is_some_and(CancellationToken::is_cancelled);
                Box::pin(async move {
                    #[derive(Debug, Deserialize)]
                    #[serde(rename_all = "camelCase", deny_unknown_fields)]
                    struct Input {
                        task_id: String,
                        target_revision: u32,
                        objective: String,
                        #[serde(default)]
                        acceptance_criteria: Vec<String>,
                    }
                    if cancelled {
                        return Err(format!("{ADJUST_TOOL} cancelled"));
                    }
                    let input: Input = serde_json::from_value(params)
                        .map_err(|error| format!("invalid {ADJUST_TOOL} parameters: {error}"))?;
                    let outcome = adjust_managed_task(
                        &handle,
                        &tool_call_id,
                        &input.task_id,
                        input.target_revision,
                        &input.objective,
                        input.acceptance_criteria,
                    )?;
                    let verb = if outcome.replayed {
                        "Already adjusted"
                    } else {
                        "Adjusted"
                    };
                    text_result(
                        format!(
                            "{verb} task “{}” (id: {}, revision: {}) — {}; any older conclusion is void.",
                            outcome.task.title,
                            outcome.task.task_id,
                            outcome.task.revision,
                            outcome.destination
                        ),
                        json!({
                            "task": identity(&outcome.task),
                            "objective": outcome.task.objective,
                            "criteria": outcome.task.criteria,
                            "replayed": outcome.replayed,
                            "destination": outcome.destination,
                        }),
                    )
                })
            },
        ),
    }
}

/// `stop_task`: the main agent's stop of a managed task.
fn stop_tool(handle: DispatchHandle) -> AgentTool {
    AgentTool {
        name: STOP_TOOL.into(),
        label: "Stop Task".into(),
        description: "Stop a managed task at the user's word (\"stop the search task\"), or \
withdraw one of your own arrangements before it matters. Written work is kept and nothing \
retries on its own; only an explicit continue lifts the stop — the user's, through the task's \
own surface, or yours through a continue path the user asked for. Pass `taskId` and \
`targetRevision` (the revision you last saw). If the task is already stopped or at rest, nothing \
changes; the user's direct stop outranks every arrangement of yours."
            .into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "taskId": {
                    "type": "string",
                    "maxLength": 64,
                    "description": "The task to stop"
                },
                "targetRevision": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "The task's revision as you last saw it"
                }
            },
            "required": ["taskId", "targetRevision"],
            "additionalProperties": false
        }),
        constrained_sampling: None,
        prepare_arguments: None,
        execution_mode: None,
        execute: Arc::new(
            move |tool_call_id: &str,
                  params: &serde_json::Value,
                  signal: Option<&CancellationToken>,
                  _on_update: Option<&AgentToolUpdateCallback>| {
                let handle = handle.clone();
                let tool_call_id = tool_call_id.to_owned();
                let params = params.clone();
                let cancelled = signal.is_some_and(CancellationToken::is_cancelled);
                Box::pin(async move {
                    #[derive(Debug, Deserialize)]
                    #[serde(rename_all = "camelCase", deny_unknown_fields)]
                    struct Input {
                        task_id: String,
                        target_revision: u32,
                    }
                    if cancelled {
                        return Err(format!("{STOP_TOOL} cancelled"));
                    }
                    let input: Input = serde_json::from_value(params)
                        .map_err(|error| format!("invalid {STOP_TOOL} parameters: {error}"))?;
                    let outcome = stop_managed_task(
                        &handle,
                        &tool_call_id,
                        &input.task_id,
                        input.target_revision,
                    )
                    .await?;
                    let verb = if outcome.replayed {
                        "Already stopped"
                    } else {
                        "Stopped"
                    };
                    text_result(
                        format!(
                            "{verb} task “{}” (id: {}, revision: {}) — {}.",
                            outcome.task.title,
                            outcome.task.task_id,
                            outcome.task.revision,
                            outcome.destination
                        ),
                        json!({
                            "task": identity(&outcome.task),
                            "stopped": true,
                            "replayed": outcome.replayed,
                            "destination": outcome.destination,
                        }),
                    )
                })
            },
        ),
    }
}

/// The list label a dispatch defaults to: the objective's first line,
/// bounded — the one free-text field a summary carries.
fn bounded_title(objective: &str) -> String {
    const TITLE_LIMIT: usize = 60;
    let line = objective.lines().next().unwrap_or_default().trim();
    let mut title: String = line.chars().take(TITLE_LIMIT).collect();
    if line.chars().count() > TITLE_LIMIT {
        title.push('…');
    }
    if title.is_empty() {
        title = "Delegated task".to_owned();
    }
    title
}

#[cfg(test)]
mod tests {
    use super::*;
    use holt_proto::PendingKind;

    fn item(kind: PendingKind, goal: bool, report: bool) -> PendingMessage {
        let (workflow_result, skill_name) = if report {
            (
                Some(holt_proto::WorkflowResultMark {
                    name: "audit".into(),
                    failed: false,
                }),
                None,
            )
        } else {
            (None, None)
        };
        PendingMessage {
            message_id: "m-1".into(),
            request: holt_proto::RunRequest {
                prompt: String::new(),
                provider: holt_proto::ProviderId("openai".into()),
                model: String::new(),
                reasoning: None,
                model_options: Default::default(),
                cwd: String::new(),
                permission_mode: Default::default(),
                auto_approve: false,
                attachments: Vec::new(),
                worktree: None,
                workflow_requested: false,
            },
            kind,
            skill_name,
            extra_instructions: None,
            goal_continuation: goal,
            goal_generation: None,
            goal_round: None,
            goal_reason: String::new(),
            workflow_result,
            submitted_at: 0,
            error: None,
        }
    }

    /// The mount predicate names exactly the six exclusions §3.5 lists:
    /// an explicit /workflow turn, a workflow result report, a goal
    /// continuation, a routine run, Plan Mode, and Provider Mode — and
    /// mounts on an ordinary item and on an empty queue.
    #[test]
    fn orchestration_tools_the_surface_mounts_on_an_ordinary_main_turn_alone() {
        let ordinary = item(PendingKind::Ordinary, false, false);
        assert!(mounts(Some(&ordinary), false, false, false, false));
        // An empty queue previews the chat's own next send: ordinary.
        assert!(mounts(None, false, false, false, false));
        // The six refusals.
        assert!(
            !mounts(Some(&ordinary), true, false, false, false),
            "/workflow"
        );
        assert!(
            !mounts(
                Some(&item(PendingKind::Ordinary, false, true)),
                false,
                false,
                false,
                false
            ),
            "workflow report"
        );
        assert!(
            !mounts(
                Some(&item(PendingKind::Ordinary, true, false)),
                false,
                false,
                false,
                false
            ),
            "goal continuation"
        );
        assert!(
            !mounts(Some(&ordinary), false, false, false, true),
            "routine run"
        );
        assert!(
            !mounts(Some(&ordinary), false, true, false, false),
            "plan mode"
        );
        assert!(
            !mounts(Some(&ordinary), false, false, true, false),
            "provider mode"
        );
        // A compact item is not a Turn at all: the predicate refuses it,
        // though the mount point's arm never reaches it either.
        assert!(
            !mounts(
                Some(&item(PendingKind::Compact, false, false)),
                false,
                false,
                false,
                false
            ),
            "compaction is not a Turn"
        );
    }

    fn sample_handle(data_dir: &std::path::Path) -> DispatchHandle {
        let chat = holt_proto::Chat {
            id: "root-1".into(),
            device_id: "dev-1".into(),
            title: None,
            title_source: holt_proto::TitleSource::Automatic,
            title_task_started: false,
            archived: false,
            pinned: false,
            cwd: Some(data_dir.to_string_lossy().into_owned()),
            branch: None,
            checkout_id: None,
            source_context: None,
            config: None,
            last_message_preview: None,
            last_message_at: None,
            created_at: chrono::Utc::now(),
            space_id: None,
            last_seen_at: None,
            room_gen: None,
            compact_before_next_turn: false,
            plan_mode: None,
            worktree: None,
            provider_mode: false,
            routine_run: None,
            goal: None,
        };
        let runtime = Arc::new(AgentRuntime::new(
            "dev-1".into(),
            holt_proto::WorkspaceScope::Local,
            data_dir.to_path_buf(),
            vec![chat],
            None,
            crate::mcp::McpPool::load(data_dir).unwrap(),
            None,
        ));
        let model: holt_core::ai::types::Model = serde_json::from_value(serde_json::json!({
            "id": "mock",
            "name": "Mock",
            "api": "openai-completions",
            "provider": "openai",
            "baseUrl": "http://127.0.0.1",
            "reasoning": false,
            "input": ["text"],
            "cost": { "input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0 },
            "contextWindow": 8192,
            "maxTokens": 1024
        }))
        .unwrap();
        let skills = crate::skills::Skills::new(data_dir, None);
        DispatchHandle {
            runtime,
            root_chat_id: "root-1".into(),
            params: TaskRunParams {
                model,
                api_key: "k".into(),
                reasoning: None,
                search_backend: None,
                skills,
            },
        }
    }

    /// The five dispatch tool names appear in order when constructed from
    /// a handle, using every entry of `TOOL_NAMES`.
    #[test]
    fn orchestration_tools_surface_exposes_exact_five_tool_names() {
        let dir = tempfile::tempdir().unwrap();
        let handle = sample_handle(dir.path());
        let names: Vec<String> = dispatch_tools(handle)
            .into_iter()
            .map(|tool| tool.name)
            .collect();
        assert_eq!(names, TOOL_NAMES);
    }

    /// The opening instruction carries the objective and the criteria
    /// verbatim — the contract the dispatched run opens on.
    #[test]
    fn orchestration_tools_the_dispatch_instruction_carries_the_contract() {
        let instruction = dispatch_instruction(
            "  Implement pinyin search.  ",
            &["Filters as you type".to_owned(), "  ".to_owned()],
        );
        assert!(
            instruction.contains("Objective: Implement pinyin search."),
            "{instruction}"
        );
        assert!(
            instruction.contains("- Filters as you type"),
            "{instruction}"
        );
        assert!(
            !instruction.contains("  \n"),
            "a blank criterion line leaked: {instruction}"
        );
    }

    #[test]
    fn orchestration_tools_managed_view_surfaces_files_and_filters_private_conflicts() {
        use crate::orchestration::conflicts::{Attempt, Intent, Lines, Side};
        use crate::orchestration::evidence::{EvidenceSource, FileEvidence, OpEvidence};
        use crate::orchestration::writes::ContentVersion;
        use holt_proto::TaskSeed;

        let dir = tempfile::tempdir().unwrap();
        let handle = sample_handle(dir.path());
        let collection = handle.runtime.task_collection("root-1").unwrap();

        let managed = collection
            .create_task(
                TaskSeed {
                    title: "Managed search".into(),
                    source: holt_proto::TaskSource::Root,
                    source_revision: 0,
                    created_by: TaskCreator::MainAgent,
                    access: TaskAccess::Development,
                    managed: true,
                    objective: "Implement search".into(),
                    criteria: vec!["Finds matches".into()],
                    depends_on: Vec::new(),
                },
                b"[]",
            )
            .unwrap();
        let private = collection
            .create_task(
                TaskSeed {
                    title: "Private note".into(),
                    source: holt_proto::TaskSource::Root,
                    source_revision: 0,
                    created_by: TaskCreator::User,
                    access: TaskAccess::Investigation,
                    managed: false,
                    objective: "Secret independent topic".into(),
                    criteria: Vec::new(),
                    depends_on: Vec::new(),
                },
                b"[]",
            )
            .unwrap();

        let ev = EvidenceStore::open(dir.path(), "root-1").unwrap();
        let mut op_m = OpEvidence::new(
            EvidenceSource::from_writer(
                &Writer::Task {
                    root_chat_id: "root-1".into(),
                    task_id: managed.task_id.clone(),
                },
                "run-m",
            ),
            "c1",
            "edit",
        );
        op_m.files.push(FileEvidence {
            path: std::path::PathBuf::from("src/search.rs"),
            before: ContentVersion::Absent,
            after: ContentVersion::Absent,
            diff: None,
        });
        ev.record(&op_m).unwrap();

        let mut op_u = OpEvidence::new(
            EvidenceSource::from_writer(
                &Writer::Task {
                    root_chat_id: "root-1".into(),
                    task_id: private.task_id.clone(),
                },
                "run-u",
            ),
            "c2",
            "edit",
        );
        op_u.files.push(FileEvidence {
            path: std::path::PathBuf::from("src/secret.rs"),
            before: ContentVersion::Absent,
            after: ContentVersion::Absent,
            diff: None,
        });
        ev.record(&op_u).unwrap();

        let ledger = handle.runtime.conflict_ledger("root-1").unwrap();
        let file_a = dir.path().join("src/search.rs");
        let file_b = dir.path().join("src/secret.rs");
        let file_c = dir.path().join("src/shared.rs");

        // 1. Managed task vs Main (visible both sides + diffs)
        ledger.record_overlap(
            &Attempt {
                writer: Writer::Task {
                    root_chat_id: "root-1".into(),
                    task_id: managed.task_id.clone(),
                },
                run_id: "run-m".into(),
                path: file_a,
                root: dir.path().to_path_buf(),
                intent: Intent::Whole {
                    content: "line1\nmanaged edit\n".into(),
                },
                disk: "line1\nmain edit\n".into(),
            },
            Lines { start: 1, end: 2 },
            "line1\nbase\n",
            Some(Side {
                writer: Writer::Main {
                    chat_id: "root-1".into(),
                },
                run_id: Some("run-main".into()),
                change: "replace base with main edit".into(),
            }),
        );
        // 2. Private unmanaged task vs Editor (must stay completely hidden!)
        ledger.record_overlap(
            &Attempt {
                writer: Writer::Task {
                    root_chat_id: "root-1".into(),
                    task_id: private.task_id.clone(),
                },
                run_id: "run-u".into(),
                path: file_b,
                root: dir.path().to_path_buf(),
                intent: Intent::Whole {
                    content: "private intent\n".into(),
                },
                disk: "editor edit\n".into(),
            },
            Lines { start: 0, end: 1 },
            "base\n",
            Some(Side {
                writer: Writer::Editor,
                run_id: None,
                change: "editor line".into(),
            }),
        );
        // 3. Managed task blocked by private unmanaged task (managed block shown, private id redacted)
        ledger.record_overlap(
            &Attempt {
                writer: Writer::Task {
                    root_chat_id: "root-1".into(),
                    task_id: managed.task_id.clone(),
                },
                run_id: "run-m2".into(),
                path: file_c,
                root: dir.path().to_path_buf(),
                intent: Intent::Whole {
                    content: "managed shared\n".into(),
                },
                disk: "other shared\n".into(),
            },
            Lines { start: 0, end: 1 },
            "base shared\n",
            Some(Side {
                writer: Writer::Task {
                    root_chat_id: "root-1".into(),
                    task_id: private.task_id.clone(),
                },
                run_id: Some("run-u2".into()),
                change: "private secret edit".into(),
            }),
        );

        let view = managed_view(&handle.runtime, "root-1").unwrap();
        assert_eq!(view.tasks.len(), 1);
        assert_eq!(view.tasks[0].task_id, managed.task_id);
        assert_eq!(
            view.touched_files_by_task.get(&managed.task_id),
            Some(&vec!["src/search.rs".to_owned()])
        );
        assert!(!view.touched_files_by_task.contains_key(&private.task_id));

        assert_eq!(view.conflicts.len(), 2, "{:?}", view.conflicts);
        let listed = summaries_listing(&view);
        assert!(listed.contains("src/search.rs"), "{listed}");
        assert!(listed.contains("the main chat"), "{listed}");
        assert!(!listed.contains("src/secret.rs"), "{listed}");
        assert!(!listed.contains(&private.task_id), "{listed}");
        assert!(
            listed.contains("another workspace change (outside managed tasks)"),
            "{listed}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn orchestration_tools_deduplication_and_revision_rules() {
        let dir = tempfile::tempdir().unwrap();
        let handle = sample_handle(dir.path());
        // Hold every engine-wide child slot so the task driver parks after
        // queueing its turn (record at Waiting/Slot) instead of racing the
        // assertions below by failing or completing the mock run.
        let slots = handle.runtime.subagents.slots();
        let _held_slots: Vec<_> = (0..crate::subagents::MAX_RUNNING_CHILDREN)
            .map(|_| slots.clone().try_acquire_owned().expect("free slot"))
            .collect();
        // Seed one message into root chat so root_background capture succeeds.
        handle
            .runtime
            .chat("root-1")
            .append_history(holt_core::agent::types::AgentMessage::User(
                holt_core::ai::types::UserMessage {
                    role: holt_core::ai::types::RoleUser,
                    content: holt_core::ai::types::UserContent::Text("Start".into()),
                    timestamp: 1,
                },
            ));

        let input = CreateTaskInput {
            objective: "Build search".into(),
            acceptance_criteria: vec!["Finds matches".into()],
            source_task_id: None,
            depends_on: Vec::new(),
        };
        let first = create_managed_task(&handle, "call-1", &input)
            .await
            .unwrap();
        assert!(!first.replayed);
        assert_eq!(first.task.revision, 1);
        // The delivery wakes a task driver; wait until it has queued the
        // turn in the record (and parked at the held slots) so the stop
        // below acts on a deterministic queued task, not a pre-pop Idle.
        let collection = handle.runtime.task_collection("root-1").unwrap();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let phase = collection
                .snapshot()
                .tasks
                .into_iter()
                .find(|task| task.task_id == first.task.task_id)
                .map(|task| task.phase);
            if phase == Some(TaskPhase::Waiting) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the task driver never queued the first turn: {phase:?}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        // Exact replay under ("call-1", "create") succeeds without minting a second task.
        let replay = create_managed_task(&handle, "call-1", &input)
            .await
            .unwrap();
        assert!(replay.replayed);
        assert_eq!(replay.task.task_id, first.task.task_id);

        // Same ("call-1", "create") with different parameters is refused.
        let conflict = create_managed_task(
            &handle,
            "call-1",
            &CreateTaskInput {
                objective: "Build something else".into(),
                ..input.clone()
            },
        )
        .await
        .unwrap_err();
        assert!(conflict.contains("different"), "{conflict}");

        // Same raw request_id "call-1" under a DIFFERENT action ("adjust") succeeds cleanly.
        let adjusted = adjust_managed_task(
            &handle,
            "call-1",
            &first.task.task_id,
            1,
            "Build fuzzy search",
            vec!["Covers typos".into()],
        )
        .unwrap();
        assert!(!adjusted.replayed);
        assert_eq!(adjusted.task.revision, 2);

        // Replaying ("call-1", "adjust") with original targetRevision=1 succeeds cleanly
        // even though the task is already at revision 2.
        let adjusted_replay = adjust_managed_task(
            &handle,
            "call-1",
            &first.task.task_id,
            1,
            "Build fuzzy search",
            vec!["Covers typos".into()],
        )
        .unwrap();
        assert!(adjusted_replay.replayed);
        assert_eq!(adjusted_replay.task.revision, 2);

        // Fresh adjust call with stale targetRevision=1 is refused.
        let stale = adjust_managed_task(
            &handle,
            "call-2",
            &first.task.task_id,
            1,
            "Build exact search",
            Vec::new(),
        )
        .unwrap_err();
        assert!(stale.contains("revision 2, not 1"), "{stale}");

        // Stop with ("call-1", "stop") at revision 2 succeeds, and replays cleanly.
        let stopped = stop_managed_task(&handle, "call-1", &first.task.task_id, 2)
            .await
            .unwrap();
        assert!(!stopped.replayed);
        assert_eq!(stopped.task.phase, TaskPhase::Stopped);
        let stop_replay = stop_managed_task(&handle, "call-1", &first.task.task_id, 2)
            .await
            .unwrap();
        assert!(stop_replay.replayed);
    }
}
