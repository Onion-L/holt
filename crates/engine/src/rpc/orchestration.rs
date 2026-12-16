//! The orchestration task RPC slice (dynamic-orchestration tech design
//! §3.8): `CreateChatTask`, `CommandChatTask`, `WatchChatTasks`, and
//! `WatchTaskMessages` over the orchestration modules.
//!
//! - **Create** composes the pieces the earlier slices own — the legacy
//!   eligibility check ([`crate::orchestration::legacy`]), the inherited
//!   background ([`crate::orchestration::snapshot`]), the collection store,
//!   and the requestId-deduplicated delivery ([`crate::orchestration::inbox`])
//!   — so a first continuation and a retried one land on the same task with
//!   the message sent exactly once. Concurrency-safe by construction: two
//!   first creates race the store's unique `(rootChatId, legacyDocId)`
//!   index, and both then dedupe their identical first send on the
//!   requestId.
//! - **Command** validates root ownership and the target revision before
//!   anything moves, then routes to the lifecycle slice's stop and continue
//!   or the delivery path. The tagged action keeps task-level and
//!   collection-level targets distinct; the collection-level actions are
//!   refused as unsupported until their slices.
//! - **Watches** are strictly read-only — dropping one cancels nothing
//!   that runs. The task list publishes on the collection's commit watch
//!   and the chat's transcript watch; the task messages re-read the task's
//!   transcript document and diff it per subscriber, with a continued
//!   legacy child's finished document spliced ahead as the read-only
//!   prefix.
//!
//! Error kinds a client can branch on: an expired `targetRevision` carries
//! [`RpcErrorCode::StaleTask`]; a declared-but-unserved action carries
//! [`RpcErrorCode::UnsupportedAction`]; storage failures and refusals
//! (unknown root or task, an unverified legacy record, an unconfigured
//! provider) surface as plain failures carrying the engine's own message.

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
    CreateChatTaskReply, CreateChatTaskRequest, TaskListFrame, TaskListTask, TaskSourceBoundary,
    TaskUsageSummary, WatchChatTasksRequest, WatchTaskMessagesRequest,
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

impl EngineService {
    pub(super) async fn create_chat_task(
        &self,
        params: serde_json::Value,
    ) -> Result<RpcReply, RpcError> {
        let request: CreateChatTaskRequest = parse_params(params)?;
        let request_id = request.request_id.trim().to_owned();
        if request_id.is_empty() {
            return Err(RpcError::BadParams("requestId is required".into()));
        }
        // This slice serves the legacy continuation; the other sources
        // arrive with the side-chat slices and are refused rather than
        // half-served.
        let doc_id = match &request.source {
            TaskSource::LegacyChild { doc_id } => doc_id.clone(),
            other => {
                return Err(RpcError::Coded {
                    code: RpcErrorCode::UnsupportedAction,
                    message: format!(
                        "only the legacyChild source is served; {other:?} arrives with the \
                         side-chat slices"
                    ),
                });
            }
        };
        let runtime = self.runtime.clone();
        let collection = self.task_collection(&request.chat_id)?;
        // The index first, exactly like the eligibility listing's bound
        // branch and the continuation's own find-first: a document already
        // bound to a task RETURNS to that task — a repeat query and a
        // re-clicked entry stand on the index whatever its records look
        // like now (§3.1: 再点原入口回到同一任务). Verification gates
        // creation only, so it runs for a still-unbound document — where a
        // cross-root, running, scripted, structured, or unprovable record
        // is refused with its own reason, not with a context-shaped one.
        let indexed = crate::orchestration::legacy::indexed_task(&collection, &doc_id);
        if indexed.is_none() {
            crate::orchestration::legacy::verify(&runtime, &request.chat_id, &doc_id)
                .map_err(|error| RpcError::Failed(error.to_string()))?;
        }
        // The executor model resolves next: its context window bounds how
        // much of the inherited background a NEW task starts with (an
        // indexed one keeps the background it was created with).
        let run_params = self
            .resolve_task_params(&request.provider, &request.model, request.reasoning)
            .await?;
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
            .unwrap_or_else(|| "Continued conversation".into());
        let objective = request
            .objective
            .unwrap_or_else(|| bounded_objective(&request.message));
        let continuation = crate::orchestration::legacy::continue_child(
            &runtime,
            &request.chat_id,
            &doc_id,
            crate::orchestration::legacy::LegacySeed {
                title,
                objective,
                criteria: request.criteria,
                background,
            },
        )
        .map_err(|error| RpcError::Failed(error.to_string()))?;
        // The reply reports the cut the task's STORED background holds:
        // the fresh capture on a created task (the bytes just written),
        // the original cut on a found one — a repeat query must not move
        // the boundary a previous create reported.
        let source_boundary = stored_source_boundary(
            collection
                .task_background(&continuation.task.task_id)
                .map_err(|error| RpcError::Failed(error.to_string()))?,
        )?;
        // The first send rides the deduplicated delivery path: a concurrent
        // first create, or a retry of this one, replays the receipt instead
        // of sending the message twice. The driver splices the stored
        // background onto the task's first turn at admission.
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
        RpcReply::value(&CreateChatTaskReply {
            task_id: continuation.task.task_id,
            created: continuation.created,
            revision: continuation.task.revision,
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
                let receipt = crate::orchestration::inbox::deliver_supplement(
                    &runtime,
                    &request.chat_id,
                    &task_id,
                    request.request_id.trim(),
                    &payload,
                    run_params,
                )
                .await
                .map_err(RpcError::Failed)?;
                let record = self.task_record(&request.chat_id, &task_id)?;
                RpcReply::value(&ChatTaskCommandReply {
                    task: record.summary(),
                    input_id: Some(receipt.input_id),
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
                })
            }
            ChatTaskAction::SetParallelRuns { .. } | ChatTaskAction::OverallCheck {} => {
                Err(RpcError::Coded {
                    code: RpcErrorCode::UnsupportedAction,
                    message: "the collection-level actions arrive with the task-list and \
                              review slices; this surface serves the per-task send, stop, \
                              and continue"
                        .into(),
                })
            }
        }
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
        let watch = TaskListWatch {
            runtime: self.runtime.clone(),
            collection: collection.clone(),
            table,
            data_dir: self.data_dir.clone(),
            chat_id: request.chat_id,
            seq: 0,
            collection_rx: collection.subscribe(),
            transcript_rx: chat.transcript_tx.subscribe(),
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

    /// The send-time resolution of a task run's model pieces — the way
    /// Turn admission resolves its own: provider and key enter as one
    /// version of the pair.
    async fn resolve_task_params(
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

/// The `WatchChatTasks` subscription state: the collection's commit watch
/// plus the chat's transcript watch, a frame per coalesced change.
struct TaskListWatch {
    runtime: Arc<AgentRuntime>,
    collection: Arc<TaskCollection>,
    table: Arc<TaskRunTable>,
    data_dir: PathBuf,
    chat_id: String,
    seq: u64,
    collection_rx: watch::Receiver<CollectionSnapshot>,
    transcript_rx: watch::Receiver<Arc<Vec<SessionMessageEntry>>>,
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
            };
            changed.ok()?;
            // Collapse the burst: one quiet window, then absorb whatever
            // arrived in it — a streaming turn lands many transcript
            // changes, and each is a refresh of the same frame.
            tokio::time::sleep(COALESCE).await;
            let _ = self.collection_rx.has_changed();
            let _ = self.transcript_rx.has_changed();
            self.seq += 1;
        }
        Some(self.frame())
    }

    fn frame(&self) -> serde_json::Value {
        let snapshot = self.collection.snapshot();
        let totals = crate::usage::task_usage_totals(&self.data_dir, &self.chat_id);
        let tasks = snapshot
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
        let frame = TaskListFrame {
            chat_id: self.chat_id.clone(),
            seq: self.seq,
            collection_version: snapshot.version,
            parallel_runs: self.table.parallel_limit(),
            tasks,
            continuable: EngineService::continuable_docs(
                &self.runtime,
                &self.chat_id,
                &self.collection,
            ),
        };
        serde_json::to_value(&frame).unwrap_or_else(|error| {
            // The frame is engine-authored types; a serialization failure
            // is a bug, and an empty frame lies less than a stalled one.
            tracing::error!(target: "holt::orchestration", %error, "a task list frame failed to serialize");
            serde_json::Value::Null
        })
    }
}
