//! The orchestration task RPC slice (dynamic-orchestration tech design
//! §3.8): `SendChatMessage`, `CreateChatTask`, `CommandChatTask`,
//! `WatchChatTasks`, `WatchTaskMessages`, and `GetTaskReport` over the
//! orchestration modules.
//!
//! - **Create** composes the pieces the earlier slices own — the legacy
//!   eligibility check ([`crate::orchestration::legacy`]), the inherited
//!   background ([`crate::orchestration::snapshot`]), the collection store,
//!   and the requestId-deduplicated delivery ([`crate::orchestration::inbox`])
//!   — so a first continuation and a retried one land on the same task with
//!   the message sent exactly once. Concurrency-safe by construction: two
//!   first creates race the store's unique `(rootChatId, legacyDocId)`
//!   index, and both then dedupe their identical first send on the
//!   requestId. A `root` source (task 13) is a side chat opened from the
//!   main chat: the chat's working directory is prepared first (through
//!   the same once-only worktree preparation the main Turn's admission
//!   uses), its effective History becomes the background, and the
//!   per-requestId creation lock keeps one send from minting two tasks. A
//!   `task` source (task 25) is a new task opened from another task of the
//!   same root: the source is admitted first (this root's task, and for the
//!   main agent a managed one), its OWN conversation is captured — never
//!   the background it inherited — and every fresh requestId mints a new
//!   peer.
//! - **Command** validates root ownership and the target revision before
//!   anything moves, then routes to the lifecycle slice's stop and
//!   continue, the delivery path, or the record's own bookkeeping. The
//!   tagged action keeps task-level and collection-level targets distinct.
//!   Served on one task: `send`, `stop`, `continue`, `archive`/`unarchive`,
//!   `markRead`, `share`, `resolveConflict`, `acceptCheck`, `recheck`; on
//!   the collection: `setParallelRuns` and `overallCheck`.
//! - **Watches** are strictly read-only — dropping one cancels nothing
//!   that runs. The task list publishes on the collection's commit watch,
//!   the chat's transcript watch, and the root's conflict ledger; the task
//!   messages re-read the task's transcript document and diff it per
//!   subscriber, with a continued legacy child's finished document spliced
//!   ahead as the read-only prefix.
//!
//! Error kinds a client can branch on: an expired `targetRevision` carries
//! [`RpcErrorCode::StaleTask`]; storage failures and refusals
//! (unknown root or task, an unverified legacy record, an unconfigured
//! provider, a source chat with nothing to inherit, a source task that is
//! not this root's or holds no conversation yet, a refused development
//! request) surface as plain failures carrying the engine's own message.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use notify::Watcher as _;
use tokio::sync::watch;

use holt_doc::{
    MessagePart, SessionMessageEntry, SubagentStatus, TranscriptFrame, diff_transcript,
};
use holt_proto::{ReasoningLevel, TaskSource};
use holt_rpc::orchestration::{
    ChatTaskAction, ChatTaskCommandReply, ChatTaskCommandRequest, ContinuableLegacyDoc,
    CreateChatTaskReply, CreateChatTaskRequest, GetTaskReportReply, GetTaskReportRequest,
    SendChatMessageReply, SendChatMessageRequest, SendMessageDestination, TaskCounts,
    TaskListFrame, TaskListTask, TaskSourceBoundary, TaskUsageSummary, WatchChatTasksRequest,
    WatchTaskMessagesRequest,
};
use holt_rpc::{RpcError, RpcErrorCode, RpcReply, parse_params};

use crate::agent::AgentRuntime;
use crate::orchestration::driver::TaskRunTable;
use crate::orchestration::runtime::TaskRunParams;
use crate::orchestration::store::{CollectionSnapshot, TaskCollection};

use super::EngineService;

/// How long a burst of collection or transcript changes collapses before a
/// task-list frame fires — the same quiet window the fs watches use.
const COALESCE: Duration = Duration::from_millis(200);

/// Poll cadence for the task-transcript watch when no fs watcher covers the
/// task directory (and for the arming window before one lands).
const TRANSCRIPT_POLL: Duration = Duration::from_secs(2);

/// The objective a creation defaults to when the caller names none: the
/// first message, bounded to the metadata the record carries.
const OBJECTIVE_LIMIT: usize = 500;

/// The list label a task-source creation defaults to when the caller names
/// none — a new task opened from another task of the same root.
const PEER_TASK_TITLE: &str = "Peer task";

impl EngineService {
    /// `SendChatMessage` (dynamic-orchestration §3.4/§3.8): the ordinary
    /// main-chat send entry. One destination per requestId is recorded and
    /// either queued on the original path or answered by the busy-time
    /// short reply (never queueing or steering a live Turn). Scripted
    /// authorizations are refused before any record is written.
    pub(super) async fn send_chat_message(
        &self,
        params: serde_json::Value,
    ) -> Result<RpcReply, RpcError> {
        let request: SendChatMessageRequest = parse_params(params)?;
        crate::orchestration::reply::validate_ordinary_request(&request.request)?;
        let request_id = request.request_id.trim().to_owned();
        if request_id.is_empty() {
            return Err(RpcError::BadParams("requestId is required".into()));
        }
        let (receipt, record_id) = self
            .dispatch_ordinary_send(&request.chat_id, &request_id, request.request.clone())
            .await?;
        let destination = match receipt.destination {
            crate::orchestration::store::SendDestination::Queue => SendMessageDestination::Queue,
            crate::orchestration::store::SendDestination::BusyReply => {
                SendMessageDestination::BusyReply
            }
        };
        RpcReply::value(&SendChatMessageReply {
            message_id: receipt.message_id,
            destination,
            record_id,
        })
    }

    /// The one ordinary main-chat send path shared by `SendChatMessage`
    /// and a confirmed task share (task 33, §3.4): record the one route
    /// under requestId and either receive it on the original queue path or
    /// start the busy-time reply. Returns the receipt and, for a busy
    /// reply, its stable timeline record id.
    pub(super) async fn dispatch_ordinary_send(
        &self,
        chat_id: &str,
        request_id: &str,
        request: holt_proto::RunRequest,
    ) -> Result<(crate::orchestration::routing::SendReceipt, Option<String>), RpcError> {
        let receipt = self.receive_ordinary_send(chat_id, request_id, request.clone())?;
        let record_id = match receipt.destination {
            crate::orchestration::store::SendDestination::Queue => None,
            crate::orchestration::store::SendDestination::BusyReply => {
                let run_params = self
                    .resolve_task_params(&request.provider.0, &request.model, request.reasoning)
                    .await?;
                let cwd = self.resolve_task_cwd(chat_id).await?;
                Some(
                    crate::orchestration::reply::start_busy_reply(
                        self.clone(),
                        chat_id.to_string(),
                        request_id.to_string(),
                        request,
                        run_params,
                        cwd,
                    )
                    .await?,
                )
            }
        };
        Ok((receipt, record_id))
    }

    /// `GetTaskReport` (task 32/37): read a report or a main-timeline
    /// record body by id under its root. Cross-root ids are unknown here
    /// and refused; hidden independent discussion material never enters
    /// the root's timeline index.
    pub(super) fn get_task_report(&self, params: serde_json::Value) -> Result<RpcReply, RpcError> {
        let request: GetTaskReportRequest = parse_params(params)?;
        let collection = self.task_collection(&request.chat_id)?;
        if let Some(report_id) = request.report_id.as_deref() {
            if report_id.trim().is_empty() {
                return Err(RpcError::BadParams("reportId is required".into()));
            }
            let report = collection
                .report(report_id.trim())
                .map_err(|error| RpcError::Failed(error.to_string()))?;
            let Some(report) = report else {
                return Err(RpcError::Failed(format!(
                    "report {} is not registered in chat {}",
                    report_id, request.chat_id
                )));
            };
            return RpcReply::value(&GetTaskReportReply {
                report: Some(report),
                record: None,
            });
        }
        let Some(record_id) = request.record_id.as_deref() else {
            return Err(RpcError::BadParams(
                "reportId or recordId is required".into(),
            ));
        };
        if record_id.trim().is_empty() {
            return Err(RpcError::BadParams("recordId is required".into()));
        }
        let record = collection
            .timeline_record(record_id.trim())
            .map_err(|error| RpcError::Failed(error.to_string()))?;
        let Some(record) = record.filter(|record| record.visible) else {
            return Err(RpcError::Failed(format!(
                "timeline record {} is not registered in chat {}",
                record_id, request.chat_id
            )));
        };
        let report = record
            .report_id
            .as_deref()
            .and_then(|id| collection.report(id).ok().flatten());
        RpcReply::value(&GetTaskReportReply {
            report,
            record: Some(record),
        })
    }

    pub(super) async fn create_chat_task(
        &self,
        params: serde_json::Value,
    ) -> Result<RpcReply, RpcError> {
        let request: CreateChatTaskRequest = parse_params(params)?;
        let request_id = request.request_id.trim().to_owned();
        if request_id.is_empty() {
            return Err(RpcError::BadParams("requestId is required".into()));
        }
        let runtime = self.runtime.clone();
        let collection = self.task_collection(&request.chat_id)?;
        // One create per requestId at a time: a create submitted twice
        // under one id waits here, so the second arrival takes the receipt
        // path below instead of racing a second task into the collection.
        let _creating = self.task_create_locks.hold(&request_id).await;
        // The request-level replay comes first: a create retried under a
        // requestId the collection already answered returns the task that
        // attempt minted — whatever its source resolves to now — and never
        // mints another. The same id with a different first message is
        // refused: the original receipt stands.
        if let Some(receipt) = collection.receipt(&request_id) {
            if receipt.fingerprint
                != crate::orchestration::store::payload_fingerprint(&request.message)
            {
                return Err(RpcError::Failed(
                    crate::orchestration::store::StoreError::RequestConflict(request_id)
                        .to_string(),
                ));
            }
            let record = collection
                .snapshot()
                .tasks
                .into_iter()
                .find(|task| task.task_id == receipt.task_id)
                .ok_or_else(|| {
                    RpcError::Failed(format!(
                        "request {request_id} was answered for task {}, which the collection no \
                         longer holds",
                        receipt.task_id
                    ))
                })?;
            let boundary = stored_source_boundary(
                collection
                    .task_background(&record.task_id)
                    .map_err(|error| RpcError::Failed(error.to_string()))?,
            )?;
            return RpcReply::value(&CreateChatTaskReply {
                task_id: record.task_id,
                created: false,
                revision: record.revision,
                source_boundary: boundary,
            });
        }
        // The executor model resolves next: its context window bounds how
        // much of the inherited background a NEW task starts with (an
        // indexed one keeps the background it was created with).
        let run_params = self
            .resolve_task_params(&request.provider, &request.model, request.reasoning)
            .await?;
        // Per source: what the task is minted from and how it is created.
        // A root source (task 13) is a side chat opened from the main
        // chat — its working directory is prepared first (a preparation
        // failure is its own reason), then the main chat's effective
        // History is captured as the immutable background. A legacy source
        // is the index-first continuation. A task source (task 25) is a
        // new task opened from another task of the same root.
        let (task, created) = match &request.source {
            TaskSource::Root => {
                self.resolve_task_cwd(&request.chat_id).await?;
                let title = request
                    .title
                    .clone()
                    .unwrap_or_else(|| "Side conversation".into());
                let objective = request
                    .objective
                    .clone()
                    .unwrap_or_else(|| bounded_objective(&request.message));
                // An independent, read-only discussion by default
                // (REQ-04: 手动侧聊默认独立): user-created, unmanaged.
                let task = crate::orchestration::snapshot::create_and_deliver_sourced_task(
                    &runtime,
                    &request.chat_id,
                    &request_id,
                    crate::orchestration::snapshot::SourcedTaskSpec {
                        title,
                        objective,
                        criteria: request.criteria.clone(),
                        opening_message: request.message.clone(),
                        created_by: holt_proto::TaskCreator::User,
                        access: holt_proto::TaskAccess::Investigation,
                        managed: false,
                        depends_on: Vec::new(),
                    },
                    None,
                    run_params,
                )
                .await
                .map_err(RpcError::Failed)?;
                (task, true)
            }
            TaskSource::LegacyChild { doc_id } => {
                let doc_id = doc_id.clone();
                // The index first, exactly like the eligibility listing's
                // bound branch and the continuation's own find-first: a
                // document already bound to a task RETURNS to that task —
                // a repeat query and a re-clicked entry stand on the index
                // whatever its records look like now (§3.1: 再点原入口回到
                // 同一任务). Verification gates creation only, so it runs
                // for a still-unbound document — where a cross-root,
                // running, scripted, structured, or unprovable record is
                // refused with its own reason, not with a context-shaped
                // one.
                let indexed = crate::orchestration::legacy::indexed_task(&collection, &doc_id);
                if indexed.is_none() {
                    crate::orchestration::legacy::verify(&runtime, &request.chat_id, &doc_id)
                        .map_err(|error| RpcError::Failed(error.to_string()))?;
                }
                let background = if indexed.is_none() {
                    crate::orchestration::snapshot::legacy_background(
                        &runtime,
                        &request.chat_id,
                        &doc_id,
                        run_params.model.context_window,
                    )
                    .map_err(|error| RpcError::Failed(error.to_string()))?
                } else {
                    Vec::new()
                };
                let title = request
                    .title
                    .clone()
                    .unwrap_or_else(|| "Continued conversation".into());
                let objective = request
                    .objective
                    .clone()
                    .unwrap_or_else(|| bounded_objective(&request.message));
                let continuation = crate::orchestration::legacy::continue_child(
                    &runtime,
                    &request.chat_id,
                    &doc_id,
                    crate::orchestration::legacy::LegacySeed {
                        title,
                        objective,
                        criteria: request.criteria.clone(),
                        background,
                    },
                )
                .map_err(|error| RpcError::Failed(error.to_string()))?;
                crate::orchestration::inbox::deliver_supplement(
                    &runtime,
                    &request.chat_id,
                    &continuation.task.task_id,
                    &request_id,
                    &request.message,
                    run_params,
                )
                .await
                .map_err(RpcError::Failed)?;
                (continuation.task, continuation.created)
            }
            TaskSource::Task { .. } => {
                // A new task from another task of the same root (task 25).
                // The source is admitted FIRST: a name that is not one of
                // this root's tasks — another root's, a made-up id — is
                // refused before the directory is touched, so a forged
                // source prepares no worktree and mints nothing.
                let creator = holt_proto::TaskCreator::User;
                let source = crate::orchestration::snapshot::admit_task_source(
                    &collection,
                    creator,
                    &request.source,
                )
                .map_err(|error| RpcError::Failed(error.to_string()))?;
                self.resolve_task_cwd(&request.chat_id).await?;
                let title = request
                    .title
                    .clone()
                    .unwrap_or_else(|| PEER_TASK_TITLE.into());
                let objective = request
                    .objective
                    .clone()
                    .unwrap_or_else(|| bounded_objective(&request.message));
                // An independent, read-only task by construction (REQ-04:
                // 手动侧聊默认独立) and a peer of its source for good.
                let task = crate::orchestration::snapshot::create_and_deliver_sourced_task(
                    &runtime,
                    &request.chat_id,
                    &request_id,
                    crate::orchestration::snapshot::SourcedTaskSpec {
                        title,
                        objective,
                        criteria: request.criteria.clone(),
                        opening_message: request.message.clone(),
                        created_by: creator,
                        access: holt_proto::TaskAccess::Investigation,
                        managed: false,
                        depends_on: Vec::new(),
                    },
                    source.as_ref(),
                    run_params,
                )
                .await
                .map_err(RpcError::Failed)?;
                (task, true)
            }
        };
        // The reply reports the cut the task's STORED background holds:
        // the fresh capture on a created task (the bytes just written),
        // the original cut on a found one — a repeat query must not move
        // the boundary a previous create reported.
        let source_boundary = stored_source_boundary(
            collection
                .task_background(&task.task_id)
                .map_err(|error| RpcError::Failed(error.to_string()))?,
        )?;
        RpcReply::value(&CreateChatTaskReply {
            task_id: task.task_id,
            created,
            revision: task.revision,
            source_boundary,
        })
    }

    pub(super) async fn command_chat_task(
        &self,
        params: serde_json::Value,
    ) -> Result<RpcReply, RpcError> {
        let request: ChatTaskCommandRequest = parse_params(params)?;
        if request.request_id.trim().is_empty() {
            return Err(RpcError::BadParams("requestId is required".into()));
        }
        let runtime = self.runtime.clone();
        let collection = self.task_collection(&request.chat_id)?;
        // The live table follows the stored limit: a table opened after a
        // restart starts at the default, and the collection remembers what
        // the user set.
        self.sync_parallel_limit(&request.chat_id, &collection)?;
        let archiving = matches!(request.action, ChatTaskAction::Archive { .. });
        let request_id = request.request_id.trim().to_string();
        let chat_id = request.chat_id.clone();
        match request.action {
            ChatTaskAction::Send {
                task_id,
                target_revision,
                payload,
                provider,
                model,
                reasoning,
            } => {
                let record = self.task_record(&request.chat_id, &task_id)?;
                Self::require_current_revision(&record, target_revision)?;
                let run_params = self
                    .resolve_task_params(&provider, &model, reasoning)
                    .await?;
                let outcome = crate::orchestration::inbox::send_supplement(
                    &runtime,
                    &request.chat_id,
                    &task_id,
                    request.request_id.trim(),
                    &payload,
                    run_params,
                )
                .await
                .map_err(RpcError::Failed)?;
                RpcReply::value(&ChatTaskCommandReply {
                    task: outcome.task.summary(),
                    input_id: Some(outcome.receipt.input_id),
                    shared: None,
                    ruled: None,
                })
            }
            ChatTaskAction::Stop {
                task_id,
                target_revision,
            } => {
                let record = self.task_record(&request.chat_id, &task_id)?;
                Self::require_current_revision(&record, target_revision)?;
                let stopped = crate::orchestration::lifecycle::stop_task(
                    &runtime,
                    &request.chat_id,
                    &task_id,
                )
                .await
                .map_err(RpcError::Failed)?;
                RpcReply::value(&ChatTaskCommandReply {
                    task: stopped.summary(),
                    input_id: None,
                    shared: None,
                    ruled: None,
                })
            }
            ChatTaskAction::Continue {
                task_id,
                target_revision,
                provider,
                model,
                reasoning,
            } => {
                let record = self.task_record(&request.chat_id, &task_id)?;
                Self::require_current_revision(&record, target_revision)?;
                let run_params = self
                    .resolve_task_params(&provider, &model, reasoning)
                    .await?;
                let reopened = crate::orchestration::lifecycle::continue_task(
                    &runtime,
                    &request.chat_id,
                    &task_id,
                    run_params,
                )
                .await
                .map_err(RpcError::Failed)?;
                RpcReply::value(&ChatTaskCommandReply {
                    task: reopened.summary(),
                    input_id: None,
                    shared: None,
                    ruled: None,
                })
            }
            ChatTaskAction::SetParallelRuns { runs } => {
                // 1–8, this root's alone (task 15). The limit lands in the
                // collection first — it survives a restart — then moves the
                // live table; lowering never kills a running task (admitted
                // turns keep their permits).
                collection
                    .set_parallel_runs(runs)
                    .map_err(|error| RpcError::BadParams(error.to_string()))?;
                let table = self
                    .runtime
                    .task_driver(&request.chat_id)
                    .map_err(|error| RpcError::Failed(error.to_string()))?;
                table.set_parallel_limit(runs);
                RpcReply::value(&serde_json::json!({ "parallelRuns": table.parallel_limit() }))
            }
            ChatTaskAction::Archive {
                task_id,
                target_revision,
            }
            | ChatTaskAction::Unarchive {
                task_id,
                target_revision,
            } => {
                let archive = archiving;
                let record = self.task_record(&chat_id, &task_id)?;
                Self::require_current_revision(&record, target_revision)?;
                let record = collection
                    .set_archived(&task_id, archive)
                    .map_err(|error| RpcError::Failed(error.to_string()))?;
                RpcReply::value(&ChatTaskCommandReply {
                    task: record.summary(),
                    input_id: None,
                    shared: None,
                    ruled: None,
                })
            }
            ChatTaskAction::MarkRead { task_id, event_id } => {
                // The read cursor is bookkeeping on the caller's view, not
                // a state change: no revision binding, and an id from an
                // older frame than the task's latest event is a no-op.
                let record = collection
                    .mark_read(&task_id, &event_id)
                    .map_err(|error| RpcError::Failed(error.to_string()))?;
                RpcReply::value(&ChatTaskCommandReply {
                    task: record.summary(),
                    input_id: None,
                    shared: None,
                    ruled: None,
                })
            }
            ChatTaskAction::Share {
                task_id,
                target_revision,
                payload,
            } => {
                let shared = self
                    .share_task_conclusion(
                        &chat_id,
                        &request_id,
                        &collection,
                        &task_id,
                        target_revision,
                        &payload,
                    )
                    .await?;
                let record = self.task_record(&chat_id, &task_id)?;
                RpcReply::value(&ChatTaskCommandReply {
                    task: record.summary(),
                    input_id: None,
                    shared: Some(shared),
                    ruled: None,
                })
            }
            ChatTaskAction::AcceptCheck {
                task_id,
                target_revision,
            } => {
                let record = self.task_record(&chat_id, &task_id)?;
                Self::require_current_revision(&record, target_revision)?;
                let record = collection
                    .apply_task_action(
                        &task_id,
                        crate::orchestration::model::TaskAction::AcceptCheck,
                    )
                    .map_err(|error| RpcError::Failed(error.to_string()))?;
                if record.phase == holt_proto::TaskPhase::Passed {
                    // The check closed as passed: the dependents parked on
                    // this task's prerequisite wait are woken to re-judge
                    // (task 27). The review slice's verdict calls the same
                    // transition.
                    crate::orchestration::dependencies::prerequisite_passed(
                        &self.runtime,
                        &chat_id,
                        &task_id,
                    );
                }
                RpcReply::value(&ChatTaskCommandReply {
                    task: record.summary(),
                    input_id: None,
                    shared: None,
                    ruled: None,
                })
            }
            ChatTaskAction::ResolveConflict {
                task_id,
                target_revision,
                conflict_id,
                ruling,
                note,
            } => {
                let record = self.task_record(&chat_id, &task_id)?;
                Self::require_current_revision(&record, target_revision)?;
                let ruled = self
                    .rule_conflict(&chat_id, &task_id, &conflict_id, ruling, note, &request_id)
                    .await?;
                let record = self.task_record(&chat_id, &task_id)?;
                RpcReply::value(&ChatTaskCommandReply {
                    task: record.summary(),
                    input_id: None,
                    shared: None,
                    ruled: Some(ruled),
                })
            }
            ChatTaskAction::Recheck {
                task_id,
                target_revision,
            } => {
                let record = self.task_record(&chat_id, &task_id)?;
                Self::require_current_revision(&record, target_revision)?;
                // The root chat's stored model configuration runs the
                // independent review (no model pieces ride the action).
                let config = {
                    let chats = self
                        .runtime
                        .chats
                        .read()
                        .unwrap_or_else(|error| error.into_inner());
                    chats
                        .iter()
                        .find(|row| row.id == chat_id)
                        .and_then(|row| row.config.clone())
                };
                let Some(config) = config else {
                    return Err(RpcError::BadParams(format!(
                        "chat {chat_id} has no model configuration to recheck under"
                    )));
                };
                let run_params = self
                    .resolve_task_params(&config.provider.0, &config.model, config.reasoning)
                    .await?;
                crate::orchestration::review::cancel_review(&runtime, &task_id);
                let updated = collection
                    .apply_task_action(&task_id, crate::orchestration::model::TaskAction::Recheck)
                    .map_err(|error| RpcError::Failed(error.to_string()))?;
                let review_runtime = runtime.clone();
                let review_chat = chat_id.clone();
                let review_task = task_id.clone();
                tokio::spawn(async move {
                    crate::orchestration::review::review_pending(
                        review_runtime,
                        review_chat,
                        review_task,
                        run_params,
                    )
                    .await;
                });
                RpcReply::value(&ChatTaskCommandReply {
                    task: updated.summary(),
                    input_id: None,
                    shared: None,
                    ruled: None,
                })
            }
            ChatTaskAction::OverallCheck {} => {
                let collection = self.task_collection(&chat_id)?;
                let record_id = request_id.trim().to_string();
                let report = crate::orchestration::review::run_overall_check(
                    &self.runtime,
                    &collection,
                    &chat_id,
                    &record_id,
                )
                .map_err(RpcError::Failed)?;
                let fields = collection
                    .report(&report.report_id)
                    .map_err(|error| RpcError::Failed(error.to_string()))?
                    .ok_or_else(|| {
                        RpcError::Failed(format!(
                            "report {} could not be read back",
                            report.report_id
                        ))
                    })?;
                RpcReply::value(&fields)
            }
        }
    }

    /// Rule on one of a task's write conflicts (task 22, REQ-05: 要求互斥时
    /// 向用户说明冲突和选择). The record must be an undecided conflict THIS
    /// task's write was refused into; "take mine" is checked against the
    /// file under the write locks before anything moves — one that moved
    /// since the conflict was recorded applies nothing. A ruling applies
    /// once: a replay of the request reports the first outcome, and any
    /// other answer for a decided conflict is refused.
    async fn rule_conflict(
        &self,
        chat_id: &str,
        task_id: &str,
        conflict_id: &str,
        ruling: holt_rpc::orchestration::ConflictRuling,
        note: Option<String>,
        request_id: &str,
    ) -> Result<holt_rpc::orchestration::ConflictReceipt, RpcError> {
        let ledger = self.runtime.conflict_ledger(chat_id).ok_or_else(|| {
            RpcError::Failed(format!(
                "chat {chat_id} has no conflict ledger to rule under"
            ))
        })?;
        let note = note
            .map(|note| note.trim().to_owned())
            .filter(|note| !note.is_empty());
        let (_, applied) = ledger
            .rule(
                &crate::orchestration::writes::coordinator(),
                task_id,
                conflict_id,
                match ruling {
                    holt_rpc::orchestration::ConflictRuling::KeepTheirs => {
                        crate::orchestration::conflicts::Ruling::KeepTheirs
                    }
                    holt_rpc::orchestration::ConflictRuling::TakeMine => {
                        crate::orchestration::conflicts::Ruling::TakeMine
                    }
                },
                note,
                request_id.trim(),
            )
            .await
            .map_err(RpcError::Failed)?;
        Ok(holt_rpc::orchestration::ConflictReceipt {
            conflict_id: conflict_id.to_owned(),
            ruling,
            applied,
        })
    }

    /// Hand a user-confirmed conclusion from a task to its main chat
    /// (task 16, REQ-03: 把结论发给主 Agent). ONLY `payload` goes — the
    /// text the user edited and confirmed, verbatim, nothing added — as
    /// one ordinary message on the main chat's queue through the same
    /// entry every send takes (so a
    /// live Turn queues it the way any send does, and it carries no script
    /// authorization). The send is deduplicated by requestId: a retry
    /// replays the message id and queues nothing twice, and the same id
    /// with a different payload is refused. Root ownership and the target
    /// revision are checked before anything moves. The task itself is left
    /// exactly as it was — no management change, no state change.
    async fn share_task_conclusion(
        &self,
        chat_id: &str,
        request_id: &str,
        collection: &Arc<TaskCollection>,
        task_id: &str,
        target_revision: u32,
        payload: &str,
    ) -> Result<holt_rpc::orchestration::SharedReceipt, RpcError> {
        let payload = payload.trim();
        if payload.is_empty() {
            return Err(RpcError::BadParams(
                "a share needs the confirmed conclusion text".into(),
            ));
        }
        let record = self.task_record(chat_id, task_id)?;
        let fingerprint = crate::orchestration::store::payload_fingerprint(payload);
        // Check the share receipt before `require_current_revision` so
        // retrying an already-succeeded share after the task's revision moves
        // still replays its original receipt.
        if let Some(receipt) = collection.share_receipt(request_id) {
            if receipt.fingerprint != fingerprint || receipt.task_id != task_id {
                return Err(RpcError::Failed(
                    crate::orchestration::store::StoreError::RequestConflict(
                        request_id.to_string(),
                    )
                    .to_string(),
                ));
            }
            return Ok(holt_rpc::orchestration::SharedReceipt {
                message_id: receipt.message_id,
            });
        }
        Self::require_current_revision(&record, target_revision)?;
        let chat = self
            .runtime
            .live_chat(chat_id)
            .ok_or_else(|| RpcError::Failed(format!("chat {chat_id} is not registered")))?;
        // The main chat's own stored configuration builds the message —
        // provider and key as one version of the pair, the way an
        // engine-side enqueue always does; the request's model fields name
        // the executor's, which the main chat does not ride.
        let config = {
            let chats = self
                .runtime
                .chats
                .read()
                .unwrap_or_else(|error| error.into_inner());
            chats
                .iter()
                .find(|row| row.id == chat_id)
                .and_then(|row| row.config.clone())
        };
        let Some(config) = config else {
            return Err(RpcError::BadParams(format!(
                "chat {chat_id} has no model configuration to send the conclusion under"
            )));
        };
        let _ = chat;
        let cwd = self.resolve_task_cwd(chat_id).await?;
        // The message is the confirmed body VERBATIM — the sheet previewed
        // exactly this text, so nothing else is added: no title, no framing
        // line, nothing copied from the private discussion.
        let run_request = Self::queued_run_request(&config, payload, cwd);
        // Stable per requestId: a lost receipt retries the same message id
        // instead of enqueueing the conclusion twice.
        let message_id = crate::orchestration::timeline::busy_record_id(request_id)
            .strip_prefix("reply-")
            .map(|suffix| format!("share-{suffix}"))
            .unwrap_or_else(|| format!("share-{request_id}"));
        // Confirmed shares take the same unified ordinary-send route as an
        // ordinary main message (task 16/33): queue when idle or busy-time
        // reply when the main channel is busy — only once per requestId.
        let (_, _) = self
            .dispatch_ordinary_send(chat_id, &message_id, run_request)
            .await?;
        let receipt = collection
            .record_share(request_id, &fingerprint, task_id, &message_id)
            .map_err(|error| RpcError::Failed(error.to_string()))?;
        Ok(holt_rpc::orchestration::SharedReceipt {
            message_id: receipt.message_id,
        })
    }

    pub(super) fn watch_chat_tasks(&self, params: serde_json::Value) -> Result<RpcReply, RpcError> {
        let request: WatchChatTasksRequest = parse_params(params)?;
        let collection = self.task_collection(&request.chat_id)?;
        let chat = self.runtime.live_chat(&request.chat_id).ok_or_else(|| {
            RpcError::Failed(format!("chat {} is not registered", request.chat_id))
        })?;
        let table = self
            .runtime
            .task_driver(&request.chat_id)
            .map_err(|error| RpcError::Failed(error.to_string()))?;
        // A table opened after a restart follows the limit the collection
        // stored, so the first frame reports the user's setting.
        self.sync_parallel_limit(&request.chat_id, &collection)?;
        // The root's conflict ledger is part of the frame (task 22): a
        // conflict recorded, ruled, or retired republishes it like a
        // collection change. Opened here, so a frame never misses a ledger
        // that did not exist when the watch started.
        let conflict_rx = self
            .runtime
            .conflict_ledger(&request.chat_id)
            .map(|ledger| ledger.subscribe())
            .unwrap_or_else(|| watch::channel(0).1);
        // The subscription itself is not a change.
        let _ = conflict_rx.has_changed();
        let watch = TaskListWatch {
            runtime: self.runtime.clone(),
            collection: collection.clone(),
            table,
            data_dir: self.data_dir.clone(),
            chat_id: request.chat_id,
            seq: 0,
            collection_rx: collection.subscribe(),
            transcript_rx: chat.transcript_tx.subscribe(),
            conflict_rx,
            opening: true,
        };
        let stream = futures::stream::unfold(watch, |mut watch| async move {
            let frame = watch.next_frame().await?;
            Some((frame, watch))
        });
        Ok(RpcReply::Stream(Box::pin(stream)))
    }

    pub(super) fn watch_task_messages(
        &self,
        params: serde_json::Value,
    ) -> Result<RpcReply, RpcError> {
        let request: WatchTaskMessagesRequest = parse_params(params)?;
        // Root ownership first: the task must be registered under THIS
        // chat — another chat's task id is refused, not served.
        let collection = self.task_collection(&request.chat_id)?;
        let record = self.task_record(&request.chat_id, &request.task_id)?;
        let task_dir = collection
            .task_dir_path(&request.task_id)
            .map_err(|error| RpcError::Failed(error.to_string()))?;
        // A continued legacy child's finished document rides ahead as the
        // read-only prefix, stitched by the entries' own stable ids; the
        // task's own transcript appends behind it.
        let prefix = match &record.source {
            TaskSource::LegacyChild { doc_id } => {
                let Some(parent) = crate::subagents::parent_id(doc_id) else {
                    return Err(RpcError::Failed(format!(
                        "task {} names a malformed legacy document id: {doc_id}",
                        request.task_id
                    )));
                };
                let dir = crate::subagents::directory(&self.runtime.data_dir, parent);
                crate::store::load_transcript(&dir, doc_id).unwrap_or_default()
            }
            _ => Vec::new(),
        };
        Ok(Self::watch_task_transcript(
            task_dir,
            request.task_id,
            prefix,
        ))
    }

    // ------------------------------------------------------------------
    // shared helpers
    // ------------------------------------------------------------------

    /// The collection of a registered chat; a storage failure (an unusable
    /// frame) surfaces with the engine's own message.
    fn task_collection(&self, chat_id: &str) -> Result<Arc<TaskCollection>, RpcError> {
        self.runtime
            .task_collection(chat_id)
            .map_err(|error| RpcError::Failed(error.to_string()))
    }

    /// One task's record out of its chat's collection — the root-ownership
    /// check every command and subscription runs first.
    fn task_record(&self, chat_id: &str, task_id: &str) -> Result<holt_proto::ChatTask, RpcError> {
        let collection = self.task_collection(chat_id)?;
        collection
            .snapshot()
            .tasks
            .into_iter()
            .find(|task| task.task_id == task_id)
            .ok_or_else(|| {
                RpcError::Failed(format!(
                    "task {task_id} is not registered in chat {chat_id}'s collection"
                ))
            })
    }

    /// The caller's view of the record must still be current: a command
    /// built from an older requirements version is refused with
    /// [`RpcErrorCode::StaleTask`] before anything moves, so a stale click
    /// never acts on requirements it has not seen.
    fn require_current_revision(
        record: &holt_proto::ChatTask,
        target_revision: u32,
    ) -> Result<(), RpcError> {
        if record.revision != target_revision {
            return Err(RpcError::Coded {
                code: RpcErrorCode::StaleTask,
                message: format!(
                    "task {} is at revision {}, not {target_revision}; reload the task and \
                     retry",
                    record.task_id, record.revision
                ),
            });
        }
        Ok(())
    }

    /// Move the root's live parallel limit to the one its collection
    /// stores, when a user set one (task 15). Clamped by the table to the
    /// engine-wide bound; lowering never kills a running task.
    fn sync_parallel_limit(
        &self,
        chat_id: &str,
        collection: &TaskCollection,
    ) -> Result<(), RpcError> {
        let Some(runs) = collection.parallel_runs() else {
            return Ok(());
        };
        let table = self
            .runtime
            .task_driver(chat_id)
            .map_err(|error| RpcError::Failed(error.to_string()))?;
        if table.parallel_limit() != runs.clamp(1, crate::subagents::MAX_RUNNING_CHILDREN) {
            table.set_parallel_limit(runs);
        }
        Ok(())
    }

    /// The send-time resolution of a task run's model pieces — the way
    /// Turn admission resolves its own: provider and key enter as one
    /// version of the pair.
    pub(super) async fn resolve_task_params(
        &self,
        provider: &str,
        model: &str,
        reasoning: Option<ReasoningLevel>,
    ) -> Result<TaskRunParams, RpcError> {
        let (resolved, api_key) = self.providers.model_with_key(provider, model).await;
        let Some(api_key) = api_key else {
            return Err(RpcError::Failed(format!(
                "provider {provider} is not configured"
            )));
        };
        let model = resolved.map_err(RpcError::BadParams)?;
        Ok(TaskRunParams {
            model,
            api_key,
            reasoning,
            search_backend: self.search_backend(),
            skills: self.skills.clone(),
        })
    }

    /// The finished ordinary child records this chat's task list offers:
    /// ended child documents from the chat's transcript, each bound to its
    /// task when the document already continues, or carrying the ceiling
    /// the record proves — read from the chat's own call records, never a
    /// caller-supplied role. References only: no message body is read into
    /// the frame. A fresh verify runs only for still-unbound documents;
    /// an already-bound document stands on the index even when its records
    /// were pruned since (the index is the answer, like a repeat query).
    fn continuable_docs(
        runtime: &AgentRuntime,
        chat_id: &str,
        collection: &TaskCollection,
    ) -> Vec<ContinuableLegacyDoc> {
        let entries: Vec<SessionMessageEntry> = match runtime.loaded_chat(chat_id) {
            Some(chat) => chat
                .transcript
                .read()
                .unwrap_or_else(|error| error.into_inner())
                .clone(),
            None => crate::store::load_transcript(&runtime.data_dir, chat_id).unwrap_or_default(),
        };
        let mut docs = Vec::new();
        let mut seen = HashSet::new();
        for part in entries.iter().flat_map(|entry| &entry.parts) {
            let MessagePart::Tool {
                subagent_ref: Some(doc),
                subagent_status: Some(status),
                ..
            } = part
            else {
                continue;
            };
            // Ended records only: a running or withdrawn child is not
            // finished work, and the eligibility check refuses it anyway.
            if !matches!(status, SubagentStatus::Done | SubagentStatus::Failed) {
                continue;
            }
            if !seen.insert(doc.clone()) {
                continue;
            }
            if let Some(bound) = crate::orchestration::legacy::indexed_task(collection, doc) {
                docs.push(ContinuableLegacyDoc {
                    doc_id: doc.clone(),
                    role: None,
                    access: bound.access,
                    task_id: Some(bound.task_id),
                });
                continue;
            }
            if let Ok(verified) = crate::orchestration::legacy::verify(runtime, chat_id, doc) {
                docs.push(ContinuableLegacyDoc {
                    doc_id: doc.clone(),
                    role: Some(verified.role),
                    access: verified.access,
                    task_id: None,
                });
            }
        }
        docs
    }

    /// One task's message stream: the merged view (the legacy prefix, then
    /// the task's own transcript) diffed per subscriber, refreshed on fs
    /// events over the task's document directory with a poll backstop —
    /// the task's run writes its documents per turn; no in-memory watch is
    /// shared with it, and the subscription is read-only either way.
    fn watch_task_transcript(
        task_dir: PathBuf,
        task_id: String,
        prefix: Vec<SessionMessageEntry>,
    ) -> RpcReply {
        let (mut out_tx, out_rx) = futures::channel::mpsc::channel::<serde_json::Value>(16);
        tokio::spawn(async move {
            let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<notify::Event>(256);
            // Arming blocks its caller (the macOS backend waits for the
            // watcher's runloop), so it runs on the blocking pool and the
            // stream polls until it lands.
            let mut arming = Some(tokio::task::spawn_blocking({
                let task_dir = task_dir.clone();
                move || {
                    let mut watcher =
                        notify::recommended_watcher(move |result: Result<notify::Event, _>| {
                            if let Ok(event) = result {
                                let _ = event_tx.blocking_send(event);
                            }
                        })
                        .ok();
                    let error = watcher.as_mut().and_then(|watcher| {
                        watcher
                            .watch(&task_dir, notify::RecursiveMode::Recursive)
                            .err()
                            .map(|error| error.to_string())
                    });
                    (watcher, error)
                }
            }));
            // Holds the armed watcher for the task's lifetime — dropping it
            // ends the fs watch. (Underscore name: never read, only kept.)
            let mut _armed_watcher: Option<notify::RecommendedWatcher> = None;
            let mut poll_due = Some(Instant::now() + TRANSCRIPT_POLL);
            let mut catch_up = false;
            let mut debounce = crate::git_watch::Debounce::new();
            let mut baseline: Option<Vec<SessionMessageEntry>> = None;
            let mut ticker = tokio::time::interval(Duration::from_millis(100));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                if arming.as_ref().is_some_and(|job| job.is_finished()) {
                    let (armed, error) = arming
                        .take()
                        .unwrap()
                        .await
                        .unwrap_or((None, Some("arming task panicked".to_string())));
                    let armed_ok = armed.is_some() && error.is_none();
                    if let Some(error) = error {
                        tracing::warn!(
                            target: "holt::orchestration",
                            task_id = %task_id,
                            %error,
                            "the task transcript watch is unavailable; it polls instead"
                        );
                    }
                    _armed_watcher = armed;
                    if armed_ok {
                        poll_due = None;
                    }
                    catch_up = true;
                }
                tokio::select! {
                    event = event_rx.recv() => {
                        if event.is_none() {
                            break;
                        }
                        debounce.event(Instant::now());
                    }
                    _ = ticker.tick() => {
                        // The subscription is gone even on a quiet task —
                        // end the watch instead of ticking forever.
                        if out_tx.is_closed() {
                            break;
                        }
                        let now = Instant::now();
                        let due = baseline.is_none()
                            || std::mem::take(&mut catch_up)
                            || debounce.tick(now)
                            || poll_due.is_some_and(|due| now >= due);
                        if !due {
                            continue;
                        }
                        if poll_due.is_some() {
                            poll_due = Some(now + TRANSCRIPT_POLL);
                        }
                        let own =
                            crate::store::load_transcript(&task_dir, &task_id).unwrap_or_default();
                        let mut merged = prefix.clone();
                        merged.extend(own);
                        let opening = baseline.is_none();
                        let frame = match &baseline {
                            None => TranscriptFrame::reset(merged.as_slice()),
                            Some(previous) => diff_transcript(previous, &merged),
                        };
                        baseline = Some(merged);
                        if !opening && frame.is_empty_delta() {
                            continue;
                        }
                        if let Ok(value) = serde_json::to_value(&frame)
                            && out_tx.try_send(value).is_err()
                        {
                            break;
                        }
                    }
                }
            }
        });
        RpcReply::Stream(Box::pin(out_rx))
    }
}

/// The boundary echo a creation reply carries: decoded from the task's
/// STORED background document — the reply reports the cut the storage
/// holds. `None` when the task carries no inherited context (an absent or
/// zero-byte document): there is no boundary to report.
fn stored_source_boundary(
    background: Option<Vec<u8>>,
) -> Result<Option<TaskSourceBoundary>, RpcError> {
    let Some(bytes) = background.filter(|bytes| !bytes.is_empty()) else {
        return Ok(None);
    };
    let decoded = crate::orchestration::snapshot::TaskBackground::from_json(&bytes)
        .map_err(RpcError::Failed)?;
    Ok(Some(TaskSourceBoundary {
        source: decoded.boundary.source,
        captured_at: decoded.boundary.captured_at,
        source_messages: decoded.boundary.source_messages,
        last_message_at: decoded.boundary.last_message_at,
        notices: decoded.boundary.notices,
    }))
}

/// The objective a creation carries when the caller names none: the first
/// message, bounded — the objective is metadata the record and every
/// summary repeat, not a second copy of the conversation.
fn bounded_objective(message: &str) -> String {
    let message = message.trim();
    if message.chars().count() <= OBJECTIVE_LIMIT {
        return message.to_owned();
    }
    let mut bound: String = message.chars().take(OBJECTIVE_LIMIT).collect();
    bound.push('…');
    bound
}

/// The root's undecided conflicts as the task list's decision cards
/// (task 22): the ones a task of this root was refused into — the cards a
/// task tab shows and a ruling addresses. Titles come from the frame's
/// own snapshot and the chat list; a writer with no title keeps the
/// engine's own name for it.
fn conflict_cards(
    runtime: &AgentRuntime,
    snapshot: &CollectionSnapshot,
    ledger: Option<&crate::orchestration::conflicts::RootConflicts>,
) -> Vec<holt_rpc::orchestration::TaskConflict> {
    use crate::orchestration::writes::Writer;
    use holt_rpc::orchestration::{ConflictSide, TaskConflict};

    let Some(ledger) = ledger else {
        return Vec::new();
    };
    let undecided = ledger.undecided();
    if undecided.is_empty() {
        return Vec::new();
    }
    let chats = runtime
        .chats
        .read()
        .unwrap_or_else(|error| error.into_inner());
    let label = |writer: &Writer| match writer {
        Writer::Task { task_id, .. } => snapshot
            .tasks
            .iter()
            .find(|task| task.task_id == *task_id)
            .map(|task| task.title.clone())
            .unwrap_or_else(|| writer.label()),
        Writer::Main { chat_id } | Writer::Subagent { chat_id, .. } => chats
            .iter()
            .find(|chat| chat.id == *chat_id)
            .and_then(|chat| chat.title.clone())
            .unwrap_or_else(|| writer.label()),
        Writer::Editor => writer.label(),
    };
    let side = |side: &crate::orchestration::conflicts::Side| ConflictSide {
        label: label(&side.writer),
        change: side.change.clone(),
    };
    undecided
        .into_iter()
        .filter(|conflict| matches!(conflict.mine.writer, Writer::Task { .. }))
        .map(|conflict| TaskConflict {
            id: conflict.id.clone(),
            task_id: match &conflict.mine.writer {
                Writer::Task { task_id, .. } => task_id.clone(),
                _ => String::new(),
            },
            path: conflict.path.clone(),
            mine: side(&conflict.mine),
            theirs: conflict.theirs.as_ref().map(&side),
            lines: conflict.region.display(),
            waiting: ledger.is_waiting(&conflict.id),
            at: conflict.at,
        })
        .collect()
}

/// The `WatchChatTasks` subscription state: the collection's commit watch,
/// the chat's transcript watch, and the root's conflict ledger — a frame
/// per coalesced change on any of them.
struct TaskListWatch {
    runtime: Arc<AgentRuntime>,
    collection: Arc<TaskCollection>,
    table: Arc<TaskRunTable>,
    data_dir: PathBuf,
    chat_id: String,
    seq: u64,
    collection_rx: watch::Receiver<CollectionSnapshot>,
    transcript_rx: watch::Receiver<Arc<Vec<SessionMessageEntry>>>,
    /// The root's conflict ledger (task 22).
    conflict_rx: watch::Receiver<u64>,
    opening: bool,
}

impl TaskListWatch {
    /// The next frame: the opening snapshot, then one per coalesced change
    /// on either watch. `None` ends the stream — a watch's sender died,
    /// which only the engine's teardown does.
    async fn next_frame(&mut self) -> Option<serde_json::Value> {
        if self.opening {
            self.opening = false;
        } else {
            let changed = tokio::select! {
                changed = self.collection_rx.changed() => changed,
                changed = self.transcript_rx.changed() => changed,
                // A conflict's ledger has no error channel: it only ends
                // with the engine.
                _ = self.conflict_rx.changed() => Ok(()),
            };
            changed.ok()?;
            // Collapse the burst: one quiet window, then absorb whatever
            // arrived in it — a streaming turn lands many transcript
            // changes, and each is a refresh of the same frame.
            tokio::time::sleep(COALESCE).await;
            let _ = self.collection_rx.has_changed();
            let _ = self.transcript_rx.has_changed();
            let _ = self.conflict_rx.has_changed();
            self.seq += 1;
        }
        Some(self.frame())
    }

    fn frame(&self) -> serde_json::Value {
        let snapshot = self.collection.snapshot();
        let totals = crate::usage::task_usage_totals(&self.data_dir, &self.chat_id);
        let tasks: Vec<TaskListTask> = snapshot
            .tasks
            .iter()
            .map(|task| TaskListTask {
                summary: task.summary(),
                usage: totals
                    .get(&task.task_id)
                    .map(|totals| TaskUsageSummary {
                        gross_tokens: totals.gross,
                        records: totals.records,
                    })
                    .unwrap_or_default(),
            })
            .collect();
        let conflicts = conflict_cards(
            &self.runtime,
            &snapshot,
            self.runtime
                .cached_conflict_ledger(&self.chat_id)
                .as_deref(),
        );
        let mut counts = TaskCounts::of(&tasks);
        counts.conflicts = conflicts.len() as u32;
        let frame = TaskListFrame {
            chat_id: self.chat_id.clone(),
            seq: self.seq,
            collection_version: snapshot.version,
            parallel_runs: self.table.parallel_limit(),
            counts,
            // The root's task spend in total: the ledger's task-stamped
            // records, summed the way the rows are.
            usage: totals
                .values()
                .fold(TaskUsageSummary::default(), |sum, totals| {
                    TaskUsageSummary {
                        gross_tokens: sum.gross_tokens + totals.gross,
                        records: sum.records + totals.records,
                    }
                }),
            tasks,
            continuable: EngineService::continuable_docs(
                &self.runtime,
                &self.chat_id,
                &self.collection,
            ),
            conflicts,
            timeline: self.collection.timeline_index(),
        };
        serde_json::to_value(&frame).unwrap_or_else(|error| {
            // The frame is engine-authored types; a serialization failure
            // is a bug, and an empty frame lies less than a stalled one.
            tracing::error!(target: "holt::orchestration", %error, "a task list frame failed to serialize");
            serde_json::Value::Null
        })
    }
}
