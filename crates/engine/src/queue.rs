//! Durable typed-command admission and per-chat serial execution: ordinary
//! messages, skill invocations (each its own Turn), and manual Compaction
//! (the same execution channel, never a Turn — ADR-compaction-is-not-a-turn).

use std::{
    collections::HashSet,
    io::Write,
    panic::AssertUnwindSafe,
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering},
};

use futures::FutureExt as _;
use holt_doc::MessagePart;
use holt_proto::{
    ChatGoalState, GOAL_BLOCK_HEADER, GoalActivity, GoalActivityPhase, GoalStatus, MessageQueue,
    PendingKind, PendingMessage, RunOutcome, RunRequest, SessionStatus,
};
use holt_rpc::{RpcError, turns::TurnTerminalEvent};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// How long the queue driver holds the next queued Turn while waiting for
/// a change-set watcher to emit the settled Turn's final frame. The UI's
/// card must land before the queued message's doc frames (user-visible
/// order); with no watcher attached the wait expires and the next Turn
/// starts anyway.
const FINAL_FRAME_WATCH_GRACE: std::time::Duration = std::time::Duration::from_millis(500);

use crate::{
    EngineService,
    agent::{ChatRuntime, TurnEnd, run_agent_command},
};

/// What one driver iteration produced: a real main-chat Turn's terminal
/// outcome (terminal-event eligible, ADR-turn-completion-is-an-engine-owned-event), or work outside the Turn
/// model — a manual Compaction or a pre-Turn admission failure — as its
/// plain settle pair.
enum DriverOutcome {
    Turn(TurnEnd),
    Settled((bool, Option<String>)),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct StartedMessage {
    pub message: PendingMessage,
    pub timestamp: i64,
    /// How many times a restart resumed this Turn
    /// (ADR-turns-resume-from-an-intent-journal): bumped durably before each
    /// relaunch, so a Turn that keeps crashing the app stops resuming.
    #[serde(default)]
    pub resumes: u32,
    /// The user stopped this Turn (Stop, Steer, a last-message edit).
    /// Recorded before the cancel fires, so a quit that beats the Turn's
    /// own settle can never resume what the user ended.
    #[serde(default)]
    pub stopped: bool,
}

/// Admission and crash recovery must echo the same entry. Internal
/// follow-ups keep a rewind anchor but their instructions stay model-only.
pub(crate) fn turn_entry(
    item: &PendingMessage,
    parts: Vec<MessagePart>,
    timestamp: i64,
    device_id: &str,
) -> holt_doc::SessionMessageEntry {
    let followup = item.is_timeline_followup();
    holt_doc::SessionMessageEntry {
        id: item.message_id.clone(),
        role: if followup {
            holt_doc::MessageRole::System
        } else {
            holt_doc::MessageRole::User
        },
        parts: if followup { Vec::new() } else { parts },
        created_at: timestamp,
        device_id: device_id.to_owned(),
        status: None,
        continuation_of: None,
    }
}

/// Whether a pending item may derive Workflow authorization from its marker.
/// Engine-owned reports and continuations never can, even when a user edits
/// their text; ordinary user messages can.
fn workflow_marker_authorization_allowed(item: &PendingMessage) -> bool {
    item.kind == PendingKind::Ordinary && !item.goal_continuation && item.workflow_result.is_none()
}

/// Promote a pre-`workflowRequested` ordinary `/workflow` queue item.
/// Returns whether the item changed; reports, goals, and existing true flags
/// are deliberately untouched. Pending and started rows share this predicate.
fn migrate_legacy_workflow_request(item: &mut PendingMessage) -> bool {
    if workflow_marker_authorization_allowed(item)
        && !item.request.workflow_requested
        && holt_proto::prompt_requests_workflow(&item.request.prompt)
    {
        item.request.workflow_requested = true;
        return true;
    }
    false
}

/// How a queued item reaches `start_turn`: admitted from pending, or the
/// started Turn a restart cut off, relaunched where it stopped
/// (ADR-turns-resume-from-an-intent-journal).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Admission {
    Queued,
    Resume,
}

/// Consecutive restart resumptions after which a Turn is recovered as
/// interrupted instead (ADR-turns-resume-from-an-intent-journal).
pub(crate) const RESUME_LIMIT: u32 = 3;

#[derive(Clone, Default, Serialize, Deserialize)]
struct Record {
    pending: Vec<PendingMessage>,
    #[serde(default)]
    priority: Vec<String>,
    #[serde(default)]
    priority_only: bool,
    paused: bool,
    started: Option<StartedMessage>,
    accepted: HashSet<String>,
    /// ADR-attended-sends-run-through-a-paused-queue: the one attended send granted admission through a pause —
    /// a message id bound at first acceptance, served by `head` ahead of
    /// priority, consumed by `start`, and never set for a redelivered id.
    #[serde(default)]
    attended_grant: Option<String>,
    /// Goal and its queue work cross the same replacement boundary. An
    /// empty goal inside this record is a tombstone for the old chat row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    goal: Option<GoalRecord>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct GoalRecord {
    pub state: Option<ChatGoalState>,
    /// A chat can have a Goal before its first Turn captures a ChatConfig.
    /// The start request's settings seed a later Resume in that case.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_seed: Option<RunRequest>,
    #[serde(default, skip_serializing_if = "HashSet::is_empty")]
    pub creation_ids: HashSet<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum GoalQueueChange {
    Keep,
    Replace,
    Stop,
}

struct DriverActivity {
    message_id: String,
    generation: Option<String>,
    phase: Option<GoalActivityPhase>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CommitKind {
    Queue,
    Rewind,
    Goal,
}

impl Record {
    /// A settled queue with no remaining work is clean: not paused, no
    /// single-run scope, no outstanding grant. Callers settle the executing
    /// command first and check the queue-level error themselves.
    fn clear_pause_when_empty(&mut self) {
        if self.pending.is_empty() {
            self.paused = false;
            self.priority_only = false;
            self.attended_grant = None;
        }
    }

    fn sweep_goal_work(&mut self, keep: impl Fn(&PendingMessage) -> bool) {
        self.pending
            .retain(|item| !item.goal_continuation || keep(item));
        let pending = &self.pending;
        self.priority
            .retain(|id| pending.iter().any(|item| &item.message_id == id));
        if self
            .attended_grant
            .as_ref()
            .is_some_and(|id| !pending.iter().any(|item| &item.message_id == id))
        {
            self.attended_grant = None;
        }
    }
}

pub(crate) struct Queue {
    record: Record,
    path: PathBuf,
    /// The last durable read, write or confirmation that failed. With
    /// `unreadable` it holds the pause and blocks commits until a save
    /// succeeds; the text is the engine's untranslated reason
    /// (ADR-storage-errors-surface-outside-the-queue).
    storage_error: Option<String>,
    /// The started Turn's own failure that paused the remaining work. The
    /// text lives on the transcript row; here it only holds the pause
    /// against the self-clearing paths until an explicit Continue or a save.
    turn_error: Option<String>,
    unreadable: bool,
    /// A confirm or an unfinished durable rewind fences admission without
    /// rewriting the user's persisted pause.
    rewind_hold: bool,
    /// Once the durable record exists, ordinary queue mutations stay fenced
    /// until the whole rewind has finished.
    rewind_blocked: bool,
    driver_activity: Option<DriverActivity>,
    goal_wait: Option<GoalActivity>,
    goal_answer: Option<String>,
    pub tx: watch::Sender<serde_json::Value>,
}

impl Queue {
    pub fn load(data_dir: &Path, chat_id: &str) -> Self {
        let path = data_dir.join("queues").join(format!("{chat_id}.json"));
        let result = if !crate::store::id_is_path_safe(chat_id) {
            Err("invalid chatId".into())
        } else {
            match std::fs::read(&path) {
                Ok(bytes) => serde_json::from_slice::<Record>(&bytes).map_err(|e| e.to_string()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Record::default()),
                Err(e) => Err(e.to_string()),
            }
        };
        let (mut record, storage_error) = match result {
            Ok(record) => (record, None),
            Err(error) => (
                Record::default(),
                Some(format!("Could not read the message queue: {error}")),
            ),
        };
        // Legacy `/skill` items ride the ordinary flow since inline mentions
        // (ADR-skill-invocation-is-an-inline-mention): migrate at load so nothing downstream — the queue
        // panel, the driver, the edit surface — ever sees a fresh Skill
        // item. The prompt becomes the mention text the admission path
        // resolves (`$name`, extra instructions after); a skill deleted in
        // the meantime just stays text, matching live mentions. Started
        // legacy items keep their kind for restart recovery, which knows
        // the old shapes.
        if storage_error.is_none() {
            let mut migrated = false;
            record.pending.retain_mut(|item| {
                if item.kind != PendingKind::Skill {
                    return true;
                }
                migrated = true;
                let name = item.skill_name.take().unwrap_or_default();
                let extra = item.extra_instructions.take().unwrap_or_default();
                item.kind = PendingKind::Ordinary;
                if name.is_empty() {
                    // A corrupted record carries nothing resolvable — drop
                    // it rather than queue an empty message.
                    return !extra.trim().is_empty();
                }
                item.request.prompt = if extra.trim().is_empty() {
                    format!("${name}")
                } else {
                    format!("${name}\n\n{extra}")
                };
                true
            });
            // Legacy `/workflow` items queued or started before `workflowRequested`
            // existed carry the exact standalone marker line in `request.prompt`.
            // Promote only ordinary non-continuation, non-workflow-result rows,
            // and only commit when something actually changed so ordinary old
            // queues keep their exact bytes on disk.
            for item in &mut record.pending {
                migrated |= migrate_legacy_workflow_request(item);
            }
            if let Some(started) = &mut record.started {
                migrated |= migrate_legacy_workflow_request(&mut started.message);
            }
            if migrated {
                // A throwaway channel — commit never publishes; only the
                // record write matters here.
                let (tx, _) = watch::channel(serde_json::Value::Null);
                let mut queue = Self {
                    record,
                    path: path.clone(),
                    unreadable: false,
                    storage_error: None,
                    turn_error: None,
                    rewind_hold: false,
                    rewind_blocked: false,
                    driver_activity: None,
                    goal_wait: None,
                    goal_answer: None,
                    tx,
                };
                if let Err(err) = queue.commit(queue.record.clone()) {
                    tracing::warn!(target: "holt::queue", %err, "legacy skill queue migration could not persist; it will re-run on next load");
                }
                record = queue.record;
            }
        }
        let generation = record
            .goal
            .as_ref()
            .and_then(|goal| goal.state.as_ref())
            .filter(|goal| goal.status == GoalStatus::Active)
            .and_then(|goal| goal.generation.as_deref())
            .map(str::to_owned);
        record.sweep_goal_work(|item| generation.is_some() && item.goal_generation == generation);
        for item in &mut record.pending {
            if item.goal_generation != generation {
                item.goal_generation = None;
            }
        }
        if let Some(started) = &mut record.started
            && (started.message.goal_continuation || started.message.goal_generation.is_some())
            && (generation.is_none() || started.message.goal_generation != generation)
        {
            // Keep the restart journal for normal transcript/history repair,
            // while fencing its obsolete Turn from relaunch.
            started.stopped = true;
        }
        record.paused |=
            !record.pending.is_empty() || record.started.is_some() || storage_error.is_some();
        if record.started.is_none() && storage_error.is_none() {
            // A saved file's stale pause must not resurrect on an empty,
            // error-free queue (ADR-attended-sends-run-through-a-paused-queue).
            record.clear_pause_when_empty();
        }
        let (tx, _) = watch::channel(serde_json::Value::Null);
        let queue = Self {
            record,
            path,
            unreadable: storage_error.is_some(),
            storage_error,
            turn_error: None,
            rewind_hold: false,
            rewind_blocked: false,
            driver_activity: None,
            goal_wait: None,
            goal_answer: None,
            tx,
        };
        queue.publish();
        queue
    }

    /// Whether the chat's saved queue holds a started Turn — a cheap read
    /// that loads nothing else, for the launch-time resume scan.
    pub(crate) fn has_started(data_dir: &Path, chat_id: &str) -> bool {
        crate::store::id_is_path_safe(chat_id)
            && std::fs::read(data_dir.join("queues").join(format!("{chat_id}.json")))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Record>(&bytes).ok())
                .is_some_and(|record| record.started.is_some())
    }

    pub fn recover_started(&mut self) -> Option<StartedMessage> {
        if self.rewind_hold {
            return None;
        }
        self.record.started.clone()
    }

    pub(crate) fn has_started_turn(&self) -> bool {
        self.record.started.is_some()
    }

    pub fn recovered(&mut self, error: Option<String>) {
        if let Some(error) = error {
            self.unreadable = true;
            self.storage_error = Some(format!("Could not recover the interrupted Turn: {error}"));
            self.publish();
            return;
        }
        let mut next = self.record.clone();
        next.started = None;
        if let Some(generation) = self.goal_generation()
            && !self.pending_goal(generation)
            && let Some(goal) = next.goal.as_mut().and_then(|record| record.state.as_mut())
        {
            goal.status = GoalStatus::Paused;
        }
        if !self.held() {
            next.clear_pause_when_empty();
        }
        if self.commit(next).is_err() {
            self.unreadable = true;
        }
    }

    /// A failure holds the pause against the self-clearing paths: a storage
    /// failure until a save succeeds, a failed Turn until an explicit
    /// Continue (ADR-attended-sends-run-through-a-paused-queue).
    fn held(&self) -> bool {
        self.storage_error.is_some() || self.turn_error.is_some()
    }

    pub fn snapshot(&self) -> MessageQueue {
        MessageQueue {
            pending: self.record.pending.clone(),
            paused: self.record.paused,
            active_message_id: self
                .record
                .started
                .as_ref()
                .map(|s| s.message.message_id.clone()),
            error: None,
            storage_error: self.storage_error.clone(),
            goal_activity: self.goal_activity(),
        }
    }

    pub(crate) fn goal_record(&self) -> Option<&GoalRecord> {
        self.record.goal.as_ref()
    }

    /// A Goal's opening Run keeps its creation identity after admission,
    /// Clear, and restart. Generic message edits must not rewrite the
    /// objective's visible prompt independently of the Goal record.
    pub(crate) fn is_first_goal_run(&self, message_id: &str) -> bool {
        self.goal_record()
            .is_some_and(|record| record.creation_ids.contains(message_id))
            || self
                .record
                .pending
                .iter()
                .chain(self.record.started.as_ref().map(|started| &started.message))
                .any(|item| {
                    item.message_id == message_id
                        && item.goal_continuation
                        && item.goal_round.is_none()
                })
    }

    pub(crate) fn reconcile_goal(
        &mut self,
        legacy: Option<ChatGoalState>,
    ) -> Option<ChatGoalState> {
        if self.goal_record().is_none()
            && let Some(goal) = &legacy
        {
            let opening = format!("{}\n\n{GOAL_BLOCK_HEADER}", goal.text);
            let legacy_first_run = |item: &PendingMessage| {
                item.request
                    .prompt
                    .strip_prefix(&opening)
                    .is_some_and(|trailer| trailer.is_empty() || trailer.starts_with("\n\n"))
            };
            for item in &mut self.record.pending {
                item.goal_continuation |= legacy_first_run(item);
            }
            if let Some(started) = &mut self.record.started
                && legacy_first_run(&started.message)
            {
                started.stopped = true;
            }
        }
        let state = self
            .goal_record()
            .map_or(legacy, |record| record.state.clone());
        let mut goal = state?;
        if goal.status == GoalStatus::Active {
            if let Some(generation) = goal.generation.as_deref()
                && (self.pending_goal(generation) || self.may_resume_goal(generation))
            {
                return Some(goal);
            }
            goal.status = GoalStatus::Paused;
        }
        if goal.generation.is_none() {
            goal.generation = Some(uuid::Uuid::new_v4().to_string());
        }
        if self.goal() != Some(&goal) {
            let mut record = self.goal_record().cloned().unwrap_or_default();
            record.state = Some(goal.clone());
            if let Err(error) = self.commit_goal(record, None, GoalQueueChange::Replace) {
                tracing::warn!(target: "holt::goal", %error, "could not save reconstructed goal");
            }
        }
        Some(goal)
    }

    pub(crate) fn pause_goal_after_save_failure(&mut self, error: String) {
        if let Some(goal) = self
            .record
            .goal
            .as_mut()
            .and_then(|record| record.state.as_mut())
        {
            goal.status = GoalStatus::Paused;
            goal.generation = Some(uuid::Uuid::new_v4().to_string());
        }
        self.record.sweep_goal_work(|_| false);
        self.record.paused = true;
        self.storage_error = Some(error);
        self.publish();
    }

    pub(crate) fn goal(&self) -> Option<&ChatGoalState> {
        self.goal_record().and_then(|record| record.state.as_ref())
    }

    fn goal_generation(&self) -> Option<&str> {
        self.goal()
            .filter(|goal| goal.status == GoalStatus::Active)
            .and_then(|goal| goal.generation.as_deref())
    }

    pub(crate) fn pending_goal(&self, generation: &str) -> bool {
        self.record
            .pending
            .iter()
            .any(|item| item.goal_generation.as_deref() == Some(generation))
    }

    pub(crate) fn goal_waiting(&self) -> bool {
        self.goal_wait.is_some()
    }

    fn goal_activity(&self) -> Option<GoalActivity> {
        if let Some(wait) = &self.goal_wait {
            return Some(wait.clone());
        }
        let goal = self.goal()?;
        let generation = goal.generation.as_deref()?;
        let settled = match goal.status {
            GoalStatus::Paused => Some(GoalActivityPhase::Paused),
            GoalStatus::Blocked => Some(GoalActivityPhase::Blocked),
            GoalStatus::Active => None,
        };
        let phase = self
            .driver_activity
            .as_ref()
            .and_then(|activity| {
                (activity.generation.as_deref() == Some(generation))
                    .then_some(activity.phase)
                    .flatten()
            })
            .filter(|_| settled.is_none())
            .or(settled)
            .or_else(|| {
                self.pending_goal(generation)
                    .then_some(GoalActivityPhase::Queued)
            })
            .or_else(|| {
                (self.goal_answer.as_deref() == Some(generation))
                    .then_some(GoalActivityPhase::AwaitingAnswer)
            })?;
        Some(GoalActivity {
            generation: Some(generation.to_owned()),
            phase,
        })
    }

    fn begin_driver(&mut self, message: &PendingMessage, resumed: bool) {
        self.driver_activity = Some(DriverActivity {
            message_id: message.message_id.clone(),
            generation: message.goal_generation.clone(),
            phase: (!resumed && message.goal_continuation && message.goal_round.is_none())
                .then_some(GoalActivityPhase::Starting),
        });
        self.publish();
    }

    pub(crate) fn driver_phase(&mut self, message_id: &str, phase: Option<GoalActivityPhase>) {
        if let Some(activity) = &mut self.driver_activity
            && activity.message_id == message_id
        {
            activity.phase = phase;
            if phase == Some(GoalActivityPhase::Working) && activity.generation == self.goal_answer
            {
                self.goal_answer = None;
            }
            self.publish();
        }
    }

    pub(crate) fn check_goal(&mut self, message_id: &str) {
        self.driver_phase(message_id, Some(GoalActivityPhase::Checking));
    }

    pub(crate) fn await_goal_answer(&mut self, generation: &str) {
        self.goal_answer = Some(generation.to_string());
        self.publish();
    }

    pub(crate) fn is_awaiting_goal_answer(&self, generation: &str) -> bool {
        self.goal_answer.as_deref() == Some(generation)
    }

    fn finish_driver(&mut self) {
        self.driver_activity = None;
        self.goal_wait = None;
        self.publish();
    }

    /// Whether the queue's automatic execution is switched off.
    pub(crate) fn paused(&self) -> bool {
        self.record.paused
    }

    /// The request the queue runs NEXT: the item currently executing, else
    /// the head of the pending list — the occupancy denominator's first
    /// choice for as long as the queue holds work. `None` means the queue is
    /// empty, so the chat's own selection answers instead.
    pub(crate) fn next_request(&self) -> Option<&RunRequest> {
        self.record
            .started
            .as_ref()
            .map(|started| &started.message.request)
            .or_else(|| self.record.pending.first().map(|item| &item.request))
    }

    /// The queue ITEM the queue runs next — the executing one, else the
    /// head of the pending list. The Context preview's dispatch-surface
    /// condition (task 28) reads the same item `next_request` names, so
    /// the previewed tool list and the real Turn's cannot disagree.
    pub(crate) fn next_item(&self) -> Option<PendingMessage> {
        self.record
            .started
            .as_ref()
            .map(|started| started.message.clone())
            .or_else(|| self.record.pending.first().cloned())
    }

    /// Whether the queue is parked on a persistence failure (a corrupt
    /// record or a write the store could not confirm). Main-chat send
    /// routing keeps these on the original queue path so the existing
    /// storage-error handling cannot be bypassed.
    #[allow(dead_code)] // read by the send-routing slice (task 29)
    pub(crate) fn has_storage_failure(&self) -> bool {
        self.unreadable || self.storage_error.is_some()
    }

    /// Whether a rewind hold or an unfinished rewind apply fences the
    /// queue. Send routing keeps these on the original queue path so the
    /// rewind's sweep and admission fence cannot be bypassed.
    #[allow(dead_code)] // read by the send-routing slice (task 29)
    pub(crate) fn protected_by_rewind(&self) -> bool {
        self.rewind_hold || self.rewind_blocked
    }

    /// Whether the queue holds queued or executing work (the parked
    /// backlog included). A main-channel send arriving while this is true
    /// waits behind it unless the queue is deliberately paused and
    /// settled, where the attended-send rule applies instead.
    #[allow(dead_code)] // read by the send-routing slice (task 29)
    pub(crate) fn has_queued_work(&self) -> bool {
        self.record.started.is_some() || !self.record.pending.is_empty()
    }

    /// Whether no admitted work is executing. Preparation that has not yet
    /// reached the admission checkpoint still occupies the channel through
    /// the driver, so a caller granting attended admission must also check
    /// `ChatRuntime::driver_running`.
    pub(crate) fn idle(&self) -> bool {
        self.record.started.is_none() && !self.unreadable
    }

    fn publish(&self) {
        self.tx
            .send_replace(serde_json::to_value(self.snapshot()).expect("queue snapshot"));
    }

    fn commit(&mut self, record: Record) -> Result<(), RpcError> {
        self.commit_inner(record, CommitKind::Queue)
    }

    fn commit_inner(&mut self, record: Record, kind: CommitKind) -> Result<(), RpcError> {
        if self.unreadable || (self.rewind_blocked && kind != CommitKind::Rewind) {
            return Err(RpcError::Failed(self.storage_error.clone().unwrap_or_else(
                || "A rewind must finish before the queue can change".into(),
            )));
        }
        let mut renamed = false;
        let mut write = || -> Result<(), Box<dyn std::error::Error>> {
            let parent = self.path.parent().expect("queue directory");
            std::fs::create_dir_all(parent)?;
            let temp = self
                .path
                .with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
            let result = (|| -> Result<(), Box<dyn std::error::Error>> {
                let mut file = std::fs::OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .open(&temp)?;
                file.write_all(&serde_json::to_vec(&record)?)?;
                file.sync_all()?;
                std::fs::rename(&temp, &self.path)?;
                renamed = true;
                crate::store::sync_dir(parent)?;
                Ok(())
            })();
            let _ = std::fs::remove_file(temp);
            result
        };
        if let Err(error) = write() {
            if kind == CommitKind::Goal {
                if !renamed {
                    return Err(RpcError::Failed(format!(
                        "Could not save the goal: {error}"
                    )));
                }
                // The single record was replaced. Report its actual outcome
                // even if the OS cannot confirm directory durability. Crash
                // recovery will read either complete version of the record.
                tracing::warn!(target: "holt::goal", %error, "could not sync the goal record's directory");
                self.record = record;
                self.storage_error = None;
                self.turn_error = None;
                return Ok(());
            }
            // After rename the durable outcome is uncertain. Keep the new
            // identities, but require a successful save before executing.
            if renamed {
                self.record = record;
                self.record.paused = true;
            }
            self.storage_error = Some(format!("Could not save the message queue: {error}"));
            self.publish();
            return Err(RpcError::Failed(self.storage_error.clone().unwrap()));
        }
        self.record = record;
        // A save succeeded: the storage failure is over, and a failed Turn's
        // hold on the pause ends with the next durable change after it.
        self.storage_error = None;
        self.turn_error = None;
        if kind != CommitKind::Goal {
            self.publish();
        }
        Ok(())
    }

    pub(crate) fn commit_goal(
        &mut self,
        goal: GoalRecord,
        work: Option<PendingMessage>,
        change: GoalQueueChange,
    ) -> Result<(), RpcError> {
        let new_generation = goal.state.as_ref().and_then(|goal| goal.generation.clone());
        let mut next = self.record.clone();
        next.goal = Some(goal);
        if change != GoalQueueChange::Keep {
            next.sweep_goal_work(|_| false);
            for item in &mut next.pending {
                item.goal_generation = None;
            }
        }
        let wait = match change {
            GoalQueueChange::Stop if self.driver_activity.is_some() || next.started.is_some() => {
                next.paused = true;
                if let Some(started) = &mut next.started {
                    started.stopped = true;
                }
                Some(GoalActivity {
                    generation: new_generation.clone(),
                    phase: GoalActivityPhase::Stopping,
                })
            }
            _ => self.goal_wait.as_ref().map(|wait| GoalActivity {
                generation: new_generation,
                phase: wait.phase,
            }),
        };
        if let Some(work) = work {
            if !next.accepted.insert(work.message_id.clone()) {
                return Err(RpcError::BadParams("messageId was already used".into()));
            }
            next.pending.push(work);
        }
        if next.started.is_none()
            && !self.held()
            && (self.record.pending.len() != next.pending.len() || change == GoalQueueChange::Stop)
        {
            next.clear_pause_when_empty();
        }
        self.commit_inner(next, CommitKind::Goal)?;
        self.goal_wait = wait;
        if change != GoalQueueChange::Keep {
            self.goal_answer = None;
        }
        self.publish();
        Ok(())
    }

    pub fn enqueue(
        &mut self,
        request: RunRequest,
        message_id: String,
        kind: PendingKind,
        skill_name: Option<String>,
        extra_instructions: Option<String>,
        attended: bool,
    ) -> Result<(), RpcError> {
        self.enqueue_inner(
            request,
            message_id,
            kind,
            skill_name,
            extra_instructions,
            attended,
            None,
        )
    }

    /// A finished workflow's report (ADR-workflows-run-scripts-in-the-background-and-report-by-continuation):
    /// an ordinary queued run the engine enqueued, marked so its entry draws
    /// as a result row. Never attended — like a goal continuation, it does
    /// not grant itself a pass through a paused queue.
    pub fn enqueue_workflow_result(
        &mut self,
        request: RunRequest,
        message_id: String,
        mark: holt_proto::WorkflowResultMark,
    ) -> Result<(), RpcError> {
        self.enqueue_inner(
            request,
            message_id,
            PendingKind::Ordinary,
            None,
            None,
            false,
            Some(mark),
        )
    }

    /// Engine-submitted work, tagged to be swept on replacement. A first
    /// Run has a visible user bubble, continuations also carry round data.
    pub(crate) fn goal_work(
        request: RunRequest,
        message_id: String,
        generation: String,
        round: Option<holt_proto::GoalRoundKind>,
        reason: String,
    ) -> PendingMessage {
        PendingMessage {
            message_id,
            request,
            kind: PendingKind::Ordinary,
            skill_name: None,
            extra_instructions: None,
            goal_continuation: true,
            goal_generation: Some(generation),
            goal_round: round,
            goal_reason: reason,
            workflow_result: None,
            submitted_at: chrono::Utc::now().timestamp_millis(),
            error: None,
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn enqueue_inner(
        &mut self,
        request: RunRequest,
        message_id: String,
        kind: PendingKind,
        skill_name: Option<String>,
        extra_instructions: Option<String>,
        attended: bool,
        workflow_result: Option<holt_proto::WorkflowResultMark>,
    ) -> Result<(), RpcError> {
        if self.record.accepted.contains(&message_id) {
            return if self.storage_error.is_some() {
                self.commit(self.record.clone())
            } else {
                Ok(())
            };
        }
        let mut next = self.record.clone();
        next.accepted.insert(message_id.clone());
        next.pending.push(PendingMessage {
            message_id: message_id.clone(),
            request,
            kind,
            skill_name,
            extra_instructions,
            goal_continuation: false,
            goal_generation: (kind != PendingKind::Compact)
                .then(|| self.goal_generation().map(str::to_owned))
                .flatten(),
            goal_reason: String::new(),
            goal_round: None,
            workflow_result,
            submitted_at: chrono::Utc::now().timestamp_millis(),
            error: None,
        });
        // An attended send is granted only on first acceptance and only
        // through a pause: the grant, the unpause, and the solo scope are
        // one durable change, so an enqueue can never be half-granted.
        if attended && self.record.paused {
            next.attended_grant = Some(message_id);
            next.paused = false;
            next.priority_only = true;
        }
        self.commit(next)
    }

    pub(crate) fn has_accepted(&self, message_id: &str) -> bool {
        self.record.accepted.contains(message_id)
    }

    pub(crate) fn has_pending(&self, message_id: &str) -> bool {
        self.record
            .pending
            .iter()
            .any(|item| item.message_id == message_id)
    }

    pub(crate) fn started_message_id(&self) -> Option<&str> {
        self.record
            .started
            .as_ref()
            .map(|started| started.message.message_id.as_str())
    }

    pub fn enqueue_priority(
        &mut self,
        request: RunRequest,
        message_id: String,
    ) -> Result<(), RpcError> {
        // A redelivered steer already owns this id. Pushing it onto
        // `priority` again would name an item that is no longer pending.
        if self.record.accepted.contains(&message_id) {
            return Ok(());
        }
        self.enqueue(
            request,
            message_id.clone(),
            PendingKind::Ordinary,
            None,
            None,
            false,
        )?;
        let mut next = self.record.clone();
        next.priority.retain(|id| id != &message_id);
        next.priority.push(message_id);
        self.commit(next)
    }

    /// How edit/delete must answer for an id that is not waiting in the
    /// queue: a started item has already become a Turn, anything else was
    /// never (or is no longer) pending.
    fn mutation_refusal(&self, message_id: &str) -> RpcError {
        let started = self
            .record
            .started
            .as_ref()
            .is_some_and(|s| s.message.message_id == message_id);
        RpcError::Failed(if started {
            "Message is already executing".into()
        } else {
            "Message is no longer pending".into()
        })
    }

    /// Change the one editable field of a pending item: the message body.
    /// Identity, position, kind, and the captured model settings are the
    /// queue's — an item that already started is no longer editable, and a
    /// pending manual Compaction has no editable field at all (delete and
    /// resubmit instead).
    pub fn edit(&mut self, message_id: &str, prompt: String) -> Result<(), RpcError> {
        let mut next = self.record.clone();
        let Some(item) = next
            .pending
            .iter_mut()
            .find(|item| item.message_id == message_id)
        else {
            return Err(self.mutation_refusal(message_id));
        };
        if item.is_timeline_followup() {
            return Err(RpcError::Failed(
                "Automatic follow-ups cannot be edited".into(),
            ));
        }
        if self.is_first_goal_run(message_id) {
            return Err(RpcError::Failed(
                "stop the goal and submit a new /goal to change its first message".into(),
            ));
        }
        match item.kind {
            // Pending Skill items no longer exist (load-time migration,
            // ADR-skill-invocation-is-an-inline-mention); the arm edits the body like an ordinary message.
            PendingKind::Ordinary | PendingKind::Skill => {
                if prompt.trim().is_empty() {
                    return Err(RpcError::BadParams("prompt must not be empty".into()));
                }
                item.request.workflow_requested = workflow_marker_authorization_allowed(item)
                    && holt_proto::prompt_requests_workflow(&prompt);
                item.request.prompt = prompt;
            }
            PendingKind::Compact => {
                return Err(RpcError::Failed(
                    "A queued Compaction cannot be edited — delete it and submit again".into(),
                ));
            }
        }
        self.commit(next)
    }

    /// Remove a pending item. The others keep their relative order; a started
    /// item is execution's property now and is never removed here.
    pub fn delete(&mut self, message_id: &str) -> Result<bool, RpcError> {
        let mut next = self.record.clone();
        let Some(index) = next
            .pending
            .iter()
            .position(|item| item.message_id == message_id)
        else {
            return Err(self.mutation_refusal(message_id));
        };
        let removed = next.pending.remove(index);
        let mut paused_goal = false;
        if let Some(generation) = self.goal_generation()
            && removed.goal_generation.as_deref() == Some(generation)
            && (removed.goal_continuation
                || (!next
                    .pending
                    .iter()
                    .any(|item| item.goal_generation.as_deref() == Some(generation))
                    && self
                        .driver_activity
                        .as_ref()
                        .is_none_or(|activity| activity.generation.as_deref() != Some(generation))
                    && self.goal_answer.as_deref() != Some(generation)))
        {
            let goal = next
                .goal
                .as_mut()
                .and_then(|goal| goal.state.as_mut())
                .expect("active goal");
            goal.status = GoalStatus::Paused;
            goal.generation = Some(uuid::Uuid::new_v4().to_string());
            next.sweep_goal_work(|_| false);
            for item in &mut next.pending {
                item.goal_generation = None;
            }
            paused_goal = true;
        }
        next.priority.retain(|id| id != message_id);
        if next.attended_grant.as_deref() == Some(message_id) {
            next.attended_grant = None;
        }
        if next.pending.is_empty() && next.started.is_none() && !self.held() {
            next.clear_pause_when_empty();
        }
        if paused_goal {
            self.commit_inner(next, CommitKind::Goal)?;
            self.goal_answer = None;
            self.publish();
        } else {
            self.commit(next)?;
        }
        Ok(paused_goal)
    }

    /// Remove every pending item at once — the rewind confirm's sweep:
    /// queued prompts point at a conversation the cut is about to remove,
    /// so they die with it rather than running against rewound context.
    /// The pause self-clears exactly as the last delete does (nothing
    /// remains for it to protect); a started item is execution's property
    /// and is never touched here.
    pub(crate) fn clear_pending_for_rewind(&mut self) -> Result<(), RpcError> {
        let mut next = self.record.clone();
        next.pending.clear();
        next.priority.clear();
        next.attended_grant = None;
        if let Some(goal) = next.goal.as_mut().and_then(|record| record.state.as_mut()) {
            if goal.status == GoalStatus::Active {
                goal.status = GoalStatus::Paused;
                goal.generation = Some(uuid::Uuid::new_v4().to_string());
            }
            goal.objective_stated_at = None;
        }
        if next.pending.is_empty() && next.started.is_none() && !self.held() {
            next.clear_pause_when_empty();
        }
        self.commit_inner(next, CommitKind::Rewind)
    }

    pub(crate) fn hold_for_rewind(&mut self) {
        self.rewind_hold = true;
    }

    pub(crate) fn release_rewind_hold(&mut self) {
        if !self.rewind_blocked {
            self.rewind_hold = false;
        }
    }

    /// Once `rewind.json` exists, only its own idempotent queue sweep may
    /// mutate the queue until every recorded write has finished.
    pub(crate) fn begin_rewind_apply(&mut self) {
        self.rewind_hold = true;
        self.rewind_blocked = true;
    }

    pub(crate) fn block_rewind_recovery(&mut self, error: String) {
        self.rewind_hold = true;
        self.rewind_blocked = true;
        self.storage_error = Some(format!(
            "Could not finish the rewind: {error}. Reopen the chat after repairing storage"
        ));
        self.publish();
    }

    pub(crate) fn finish_rewind_apply(&mut self) {
        self.rewind_hold = false;
        self.rewind_blocked = false;
    }

    /// Load-time recovery for a message-cut record: its durable intent
    /// includes the queue sweep, whether the crash happened before or after
    /// the original confirm reached it.
    pub(crate) fn recover_rewind(&mut self) -> Result<(), RpcError> {
        if self.has_started_turn() {
            return Err(RpcError::Failed(
                "a started Turn still occupies the queue".into(),
            ));
        }
        self.begin_rewind_apply();
        self.clear_pending_for_rewind()
    }

    /// Whether the started Turn is one a restart resumes (the load-time
    /// decision also needs its History, so this is the queue's half of it):
    /// not stopped by the user, not a Compaction, under the resume limit
    /// (ADR-turns-resume-from-an-intent-journal).
    fn may_resume_goal(&self, generation: &str) -> bool {
        self.record.started.as_ref().is_some_and(|started| {
            !started.stopped
                && started.resumes < RESUME_LIMIT
                && started.message.kind != PendingKind::Compact
                && started.message.goal_generation.as_deref() == Some(generation)
        })
    }

    pub fn pause(&mut self, paused: bool) -> Result<(), RpcError> {
        let mut next = self.record.clone();
        next.paused = paused;
        let result = self.commit(next);
        if result.is_err() && paused {
            self.record.paused = true;
            self.publish();
        }
        result
    }

    /// Continue: resume automatic execution and lift the single-run scope
    /// of an outstanding attended send in one durable change. The grant
    /// itself stays — past this point it is ordering only.
    pub(crate) fn resume(&mut self) -> Result<(), RpcError> {
        let mut next = self.record.clone();
        next.paused = false;
        next.priority_only = false;
        self.commit(next)
    }

    fn head(&self) -> Option<PendingMessage> {
        let by_id =
            |record: &Record, id: &str| record.pending.iter().find(|m| m.message_id == id).cloned();
        (!self.record.paused && !self.unreadable && !self.rewind_hold)
            .then(|| {
                // The attended grant outranks everything: it exists precisely
                // to jump a promoted item parked ahead of the pause.
                self.record
                    .attended_grant
                    .as_deref()
                    .and_then(|id| by_id(&self.record, id))
                    .or_else(|| {
                        self.record
                            .priority
                            .iter()
                            .find_map(|id| by_id(&self.record, id))
                    })
                    .or_else(|| self.record.pending.first().cloned())
            })
            .flatten()
    }

    /// Move a pending item into the priority order (Run now / Steer of an
    /// existing item). Manual Compaction has no Run now action: it executes
    /// strictly in submission order.
    pub fn promote(&mut self, message_id: &str) -> Result<(), RpcError> {
        let Some(item) = self
            .record
            .pending
            .iter()
            .find(|m| m.message_id == message_id)
        else {
            return Err(self.mutation_refusal(message_id));
        };
        if item.kind == PendingKind::Compact {
            return Err(RpcError::Failed(
                "A queued Compaction executes in order and cannot run now".into(),
            ));
        }
        let mut next = self.record.clone();
        // A Run now on a paused queue keeps the rest parked; a promotion
        // landing mid-attended-run must not downgrade the outstanding solo
        // scope either (ADR-attended-sends-run-through-a-paused-queue).
        next.priority_only = next.paused || next.priority_only;
        next.priority.retain(|id| id != message_id);
        next.priority.push(message_id.to_string());
        self.commit(next)
    }

    /// Move a pending item to a new place in the queue's admission order.
    /// `before_id` names the item the moved one should precede (`None`
    /// appends). Run-now promotions live in `priority`, so the effective
    /// execution order is materialized into `pending` and `priority` is
    /// cleared: after a drag, the order the rows show is the order that
    /// runs. A no-op drop (the item keeps its slot) commits nothing.
    pub fn reorder(&mut self, message_id: &str, before_id: Option<&str>) -> Result<(), RpcError> {
        if before_id == Some(message_id) {
            return Ok(());
        }
        let mut next = self.record.clone();
        // The admission order `head` walks: the attended grant first, then
        // the priority queue, then the rest of pending.
        let pending_ids: Vec<String> = next
            .pending
            .iter()
            .map(|item| item.message_id.clone())
            .collect();
        let mut order: Vec<String> = Vec::with_capacity(pending_ids.len());
        let push_if_pending = |id: &str, order: &mut Vec<String>| {
            if pending_ids.iter().any(|pending| pending == id)
                && !order.iter().any(|queued| queued.as_str() == id)
            {
                order.push(id.to_string());
            }
        };
        if let Some(grant) = next.attended_grant.as_deref() {
            push_if_pending(grant, &mut order);
        }
        for id in &next.priority {
            push_if_pending(id, &mut order);
        }
        for id in &pending_ids {
            push_if_pending(id, &mut order);
        }
        let Some(from) = order.iter().position(|id| id == message_id) else {
            return Err(self.mutation_refusal(message_id));
        };
        let at = match before_id {
            Some(before) => order
                .iter()
                .position(|id| id == before)
                .ok_or_else(|| self.mutation_refusal(before))?,
            None => order.len(),
        };
        order.remove(from);
        let at = if at > from { at - 1 } else { at };
        if at == from {
            return Ok(());
        }
        order.insert(at, message_id.to_string());
        let reordered: Vec<PendingMessage> = order
            .iter()
            .filter_map(|id| {
                next.pending
                    .iter()
                    .find(|item| &item.message_id == id)
                    .cloned()
            })
            .collect();
        next.pending = reordered;
        next.priority.clear();
        self.commit(next)
    }

    /// The admission checkpoint: atomically move the head from pending to
    /// started and persist it before any model or tool work. Returns the
    /// admitted item, so the caller builds its Turn from the body the queue
    /// holds NOW — an edit that landed between the queue pick and this
    /// checkpoint wins.
    pub fn start(&mut self, message_id: &str, timestamp: i64) -> Result<StartedMessage, RpcError> {
        if self.rewind_hold {
            return Err(RpcError::Failed(
                "A rewind must finish before another Turn can start".into(),
            ));
        }
        if self.record.paused {
            return Err(RpcError::Failed("Message queue is paused".into()));
        }
        let mut next = self.record.clone();
        let is_head = next.attended_grant.as_deref() == Some(message_id)
            || next.priority.first().map_or_else(
                || {
                    next.pending
                        .first()
                        .is_some_and(|m| m.message_id == message_id)
                },
                |id| id == message_id,
            );
        if !is_head {
            return Err(RpcError::Failed("Message is no longer pending".into()));
        }
        let index = next
            .pending
            .iter()
            .position(|m| m.message_id == message_id)
            .expect("head exists");
        let started = StartedMessage {
            message: next.pending.remove(index),
            timestamp,
            resumes: 0,
            stopped: false,
        };
        next.priority.retain(|id| id != message_id);
        if next.attended_grant.as_deref() == Some(message_id) {
            // Single-run: the grant is spent at admission.
            next.attended_grant = None;
        }
        next.started = Some(started.clone());
        let result = self.commit(next);
        if result.is_err() && self.record.started.is_some() {
            // The rename landed but its directory sync did not. Recovery
            // must settle this checkpoint before another item can start.
            self.unreadable = true;
            self.record.paused = true;
            self.storage_error = Some("Turn admission could not be confirmed. Restore storage and reopen Holt to recover the checkpoint.".into());
            self.publish();
        }
        result.map(|()| started)
    }

    /// The resumption checkpoint (ADR-turns-resume-from-an-intent-journal):
    /// count the relaunch of the started Turn durably before any model or
    /// tool work, so a crash during the resumed run still counts.
    pub(crate) fn mark_resumed(&mut self, message_id: &str) -> Result<StartedMessage, RpcError> {
        let mut next = self.record.clone();
        let Some(started) = next
            .started
            .as_mut()
            .filter(|started| started.message.message_id == message_id)
        else {
            return Err(RpcError::Failed("Turn is no longer started".into()));
        };
        started.resumes += 1;
        let resumed = started.clone();
        self.commit(next).map(|()| resumed)
    }

    /// Record that the user is stopping the started Turn
    /// (ADR-turns-resume-from-an-intent-journal); a no-op with nothing
    /// started. Callers hold the queue lock across this and the cancel.
    pub(crate) fn mark_stopped(&mut self) -> Result<(), RpcError> {
        let mut next = self.record.clone();
        let Some(started) = next.started.as_mut().filter(|started| !started.stopped) else {
            return Ok(());
        };
        started.stopped = true;
        self.commit(next)
    }

    /// Undo one admission whose Turn never launched (its first durable
    /// write failed, issue #16): the item returns to the head of
    /// `pending` carrying the refusal as its parked error, and the queue
    /// pauses — the pre-admission failure shape, so the retry after
    /// storage recovers re-admits the same item instead of losing it.
    pub(crate) fn retract(&mut self, message_id: &str, error: String) -> Result<(), RpcError> {
        let mut next = self.record.clone();
        let Some(started) = next.started.take() else {
            return Ok(());
        };
        if started.message.message_id != message_id {
            next.started = Some(started);
            return Ok(());
        }
        let mut message = started.message;
        message.error = Some(error);
        next.pending.insert(0, message);
        next.paused = true;
        let result = self.commit(next);
        if result.is_err() && self.record.started.is_some() {
            self.unreadable = true;
            self.record.paused = true;
            self.storage_error = Some("Turn admission could not be confirmed. Restore storage and reopen Holt to recover the checkpoint.".into());
            self.publish();
        }
        result
    }

    /// Settle the active work. `error` is the Turn's own failure: it lands on
    /// the head item when admission failed, or holds the pause when the Turn
    /// had started. `storage_error` is a persistence failure of this Turn —
    /// the storage failure that failed the settle, reported as such
    /// (ADR-storage-errors-surface-outside-the-queue). `goal_phase` is applied
    /// before the commit so the settlement frame never reports an ended Goal
    /// Turn as Working. The returned Result reports whether the completion was
    /// durably recorded: the queue/session error behavior on a persistence
    /// failure is unchanged, but callers publishing downstream signals (the
    /// Turn terminal event, ADR-turn-completion-is-an-engine-owned-event) must
    /// only fire after a successful commit.
    fn finish(
        &mut self,
        success: bool,
        error: Option<String>,
        storage_error: Option<String>,
        goal_phase: Option<GoalActivityPhase>,
    ) -> Result<(), RpcError> {
        if let Some(phase) = goal_phase
            && let Some(activity) = &mut self.driver_activity
        {
            activity.phase = Some(phase);
        }
        let mut next = self.record.clone();
        let was_started = next.started.take().is_some();
        next.paused |= !success || next.priority_only;
        if was_started && next.priority_only {
            next.priority_only = false;
        }
        if !was_started && let Some(head) = next.pending.first_mut() {
            head.error = error.clone();
        }
        // The clean-state invariant outranks the failure pause: with no
        // work left and no failure holding it (this settle must not be one),
        // there is nothing for a pause to protect (ADR-attended-sends-run-through-a-paused-queue).
        if !self.held() && error.is_none() && storage_error.is_none() {
            next.clear_pause_when_empty();
        }
        if let Err(commit_error) = self.commit(next) {
            if goal_phase.is_some()
                && let Some(activity) = &mut self.driver_activity
            {
                // No verifier can run when settlement itself was not saved.
                activity.phase = Some(GoalActivityPhase::Stopping);
            }
            self.record.paused = true;
            self.unreadable |= self.record.started.is_some();
            self.storage_error = Some(commit_error.to_string());
            self.publish();
            Err(commit_error)
        } else {
            // The commit above cleared both; this settle's own failures
            // land after it.
            let mut changed = false;
            if was_started && let Some(error) = error {
                self.turn_error = Some(error);
                changed = true;
            }
            if let Some(storage_error) = storage_error {
                self.storage_error = Some(storage_error);
                changed = true;
            }
            if changed {
                self.publish();
            }
            Ok(())
        }
    }
}

impl EngineService {
    /// ADR-turns-resume-from-an-intent-journal: at launch, every chat whose
    /// queue holds a Turn a restart cut off loads now and relaunches it,
    /// rather than waiting for the chat to be opened.
    pub(crate) fn resume_cut_turns(&self) {
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let chat_ids: Vec<String> = self
            .runtime
            .chats
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|chat| chat.id.clone())
            .collect();
        for chat_id in chat_ids {
            if !Queue::has_started(&self.data_dir, &chat_id) {
                continue;
            }
            let chat = self.runtime.chat(&chat_id);
            crate::goal::refresh_projection(self, &chat);
            if chat.resume.load(Ordering::Acquire) {
                self.kick_queue(chat);
            }
        }
    }

    /// The queued manual Compaction (ADR-compaction-is-not-a-turn): never a Turn. Model and
    /// credential failures retain the head before admission. Nothing to
    /// compact settles as a notice without a model request or queue pause.
    /// The checkpoint guarantees a restart never retries a Compaction that
    /// already began. Execution
    /// publishes `Compacting`, swaps the History only on success, and
    /// touches nothing Turn-scoped — no baseline, no transcript echo.
    async fn run_queued_compaction(
        &self,
        chat: &Arc<ChatRuntime>,
        message: &PendingMessage,
        cancel: &CancellationToken,
    ) -> (bool, Option<String>) {
        let request = &message.request;
        let history = chat
            .history
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if !crate::compaction::has_compactable_content(&history) {
            // Admit even a no-op so completion and delivery deduplication
            // follow the same durable checkpoint as a real Compaction.
            let admitted = {
                let mut queue = chat.queue.lock().unwrap_or_else(|e| e.into_inner());
                if cancel.is_cancelled() || chat.is_removed() {
                    return (false, None);
                }
                queue.start(&message.message_id, chrono::Utc::now().timestamp_millis())
            };
            if let Err(error) = admitted {
                return (false, (!cancel.is_cancelled()).then(|| error.to_string()));
            }
            crate::decode::push_system_part(
                chat,
                &self.engine_info.device_id,
                format!("compaction-skipped-{}", message.message_id),
                MessagePart::Notice {
                    id: "n0".into(),
                    message: crate::compaction::nothing_to_compact_reason(&history),
                    goal: None,
                },
            );
            return (true, None);
        }
        // The model's endpoint and the key enter the run as one version of
        // the pair: a save in flight is never admitted half-applied.
        let (model, api_key) = self
            .providers
            .model_with_key(request.provider.as_str(), &request.model)
            .await;
        let model = match model {
            Ok(model) => model,
            Err(error) => return (false, Some(error.to_string())),
        };
        let Some(api_key) = api_key else {
            return (
                false,
                Some(format!("provider {} is not configured", request.provider)),
            );
        };
        if cancel.is_cancelled() || chat.is_removed() {
            return (false, None);
        }
        let admitted = {
            let mut queue = chat.queue.lock().unwrap_or_else(|e| e.into_inner());
            if cancel.is_cancelled() || chat.is_removed() {
                return (false, None);
            }
            queue.start(&message.message_id, chrono::Utc::now().timestamp_millis())
        };
        if let Err(error) = admitted {
            return (false, (!cancel.is_cancelled()).then(|| error.to_string()));
        }
        let stream_fn = self
            .runtime
            .stream_fn
            .clone()
            .unwrap_or_else(crate::stream::default_stream_fn);
        let stream_fn = crate::stream::chat_session_stream_fn(stream_fn, chat.chat_id.clone());
        self.runtime
            .set_session(&chat.chat_id, SessionStatus::Compacting);
        // A manual Compaction runs outside the Turn model: its summary
        // responses bill IMMEDIATELY (kind `compaction`), failed and
        // aborted ones included, never waiting for a Turn's batch.
        let compaction_meter = |response: &holt_core::ai::types::AssistantMessage| {
            crate::usage::record_compaction(chat, response)
        };
        let outcome = crate::compaction::compact_now(
            &history,
            &model,
            &stream_fn,
            &api_key,
            holt_doc::parts::CompactionTrigger::Manual,
            Some(cancel),
            &compaction_meter,
            // The manual path stays silent: no live chip outside a Turn.
            None,
        )
        .await;
        match outcome {
            Ok(Some(outcome)) => {
                crate::decode::record_turn_start_compaction(
                    chat,
                    &self.engine_info.device_id,
                    &outcome.record,
                );
                *chat.history.write().unwrap_or_else(|e| e.into_inner()) = outcome.messages;
                crate::usage::forget_last_report(chat);
                // A manual compaction pays the overflow debt too.
                self.runtime.take_compact_before_next_turn(&chat.chat_id);
                (true, None)
            }
            // Pre-checked above; losing the race just settles.
            Ok(None) => (true, None),
            Err(reason) => {
                // An interruption is the user's own act — settle quietly. A
                // real failure surfaces on the Transcript; the History is
                // untouched either way.
                if cancel.is_cancelled() {
                    (false, None)
                } else {
                    tracing::warn!(target: "holt::compaction", %reason, "manual compaction failed");
                    crate::decode::push_system_part(
                        chat,
                        &self.engine_info.device_id,
                        format!("compaction-failed-{}", uuid::Uuid::new_v4()),
                        MessagePart::Notice {
                            id: "n0".into(),
                            message: format!(
                                "Compaction failed ({reason}); the conversation was \
                                 left unchanged."
                            ),
                            goal: None,
                        },
                    );
                    (false, Some(format!("Compaction failed ({reason})")))
                }
            }
        }
    }

    /// Freeze one settled Turn's change set, in memory and durably (ADR-turn-change-sets-and-review
    /// ticket 02): capture the summary and its immutable per-file
    /// before/after content in ONE Git pass, freeze it, and atomically write
    /// the record under the data dir before anything may publish it. Returns
    /// the wire change set only when the record is on disk — the terminal
    /// event carries nothing it cannot durably back. Every failure is
    /// logged and swallowed: this is history, never Turn correctness.
    async fn settle_turn_change_set(
        &self,
        chat_id: &str,
        message_id: &str,
    ) -> Option<holt_proto::TurnChangeSet> {
        // An id that cannot name a record file has no durable history to
        // claim: skip before capturing, so success always means on-disk.
        crate::turn_change_store::record_path(&self.data_dir, chat_id, message_id)?;
        let snapshot = self.turn_changes.snapshot_message(chat_id, message_id)?;
        let freeze = self
            .git
            .turn_change_freeze(
                &snapshot.cwd,
                &self.engine_info.device_id,
                &snapshot.baseline,
                &snapshot.attribution.snapshot(),
            )
            .await
            .ok()?;
        self.turn_changes
            .freeze(chat_id, message_id, freeze.capture.clone());
        let record =
            crate::turn_change_store::TurnChangeRecord::frozen(message_id, &snapshot.cwd, &freeze);
        if let Err(error) = crate::turn_change_store::save(&self.data_dir, chat_id, &record) {
            tracing::warn!(
                target: "holt::turn_changes",
                chat_id,
                message_id,
                %error,
                "could not persist the Turn change set"
            );
            return None;
        }
        Some(crate::turn_changes::change_set(
            chat_id,
            message_id,
            holt_proto::TurnChangeSetPhase::Final,
            &freeze.capture,
            record.settled_at,
        ))
    }

    pub(crate) fn kick_queue(&self, chat: Arc<ChatRuntime>) {
        if chat.driver_running.swap(true, Ordering::AcqRel) {
            return;
        }
        let service = self.clone();
        let worker_chat = chat.clone();
        let task = tokio::spawn(async move {
            loop {
                let _execution = worker_chat.execution.lock().await;
                let (message, cancel, picked_id, resume) = {
                    let mut queue = worker_chat.queue.lock().unwrap_or_else(|e| e.into_inner());
                    // A Turn a restart cut off runs first, past the
                    // load-time pause that holds everything queued behind
                    // it (ADR-turns-resume-from-an-intent-journal).
                    let resume = worker_chat.take_resume();
                    let head = if worker_chat.is_removed() {
                        None
                    } else if resume {
                        queue
                            .record
                            .started
                            .as_ref()
                            .map(|started| started.message.clone())
                    } else {
                        queue.head()
                    };
                    let Some(message) = head else {
                        worker_chat.driver_running.store(false, Ordering::Release);
                        return;
                    };
                    let cancel = CancellationToken::new();
                    *worker_chat.cancel.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some(cancel.clone());
                    queue.begin_driver(&message, resume);
                    let picked_id = message.message_id.clone();
                    (message, cancel, picked_id, resume)
                };
                // The opening Goal's Starting phase is pre-admission, not a
                // same-tick value that Working may supersede before a watch
                // can observe it. Yield before admission can checkpoint it.
                if !resume && message.goal_continuation && message.goal_round.is_none() {
                    tokio::task::yield_now().await;
                }
                // One persist failure fences only the Turn that hit it:
                // every attempt starts clean, and its own admission write
                // re-establishes the fence if storage is still untrusted.
                // A chat-lifetime flag wedged the chat behind a stale
                // error long after storage recovered (issue #16).
                *worker_chat
                    .persistence_error
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = None;
                let kind = message.kind;
                let heartbeat_stop = CancellationToken::new();
                let mut heartbeat = tokio::spawn(crate::agent::heartbeat_session(
                    service.runtime.clone(),
                    worker_chat.chat_id.clone(),
                    heartbeat_stop.clone(),
                ));
                worker_chat.track_task(&heartbeat);
                let picked = picked_id.clone();
                let goal_generation = message.goal_generation.clone();
                // A panic anywhere in one iteration must not weld the chat
                // shut: the spawned driver task would die silently,
                // `driver_running` would never reset, and every later Stop
                // or submit would land on a task that no longer exists.
                // Catch it, settle the Turn as a failure, and let the loop
                // exit through the ordinary paused/empty head path.
                let iteration = AssertUnwindSafe(async {
                    let outcome = match kind {
                        PendingKind::Compact => DriverOutcome::Settled(
                            service
                                .run_queued_compaction(&worker_chat, &message, &cancel)
                                .await,
                        ),
                        PendingKind::Ordinary | PendingKind::Skill => {
                            // Pending Skill items no longer exist (load-time
                            // migration, ADR-skill-invocation-is-an-inline-mention); the arm stays for the
                            // enum. The prompt's inline mentions resolve at
                            // admission inside `start_turn`.
                            let prompt = message.request.prompt.clone();
                            let mut parts = vec![MessagePart::Text {
                                id: "t0".into(),
                                text: prompt.clone(),
                            }];
                            // A goal continuation's entry carries its round
                            // as data (ADR-goal-mode-verified-loop-at-turn-settle): the transcript draws the
                            // loop row from it, never from the prompt text.
                            if let Some(round) = message.goal_round {
                                parts.push(MessagePart::GoalRound {
                                    id: "g0".into(),
                                    round,
                                    reason: message.goal_reason.clone(),
                                });
                            }
                            // A workflow report draws as its result row the
                            // same way (ADR-workflows-run-scripts-in-the-background-and-report-by-continuation).
                            if let Some(mark) = message.workflow_result.clone() {
                                parts.push(MessagePart::WorkflowResult {
                                    id: "w0".into(),
                                    name: mark.name,
                                    failed: mark.failed,
                                });
                            }
                            let prepared = service
                                .start_turn(
                                    &worker_chat.chat_id,
                                    worker_chat.clone(),
                                    message.request,
                                    message.message_id,
                                    parts,
                                    prompt.clone(),
                                    prompt.clone(),
                                    (!resume).then_some(prompt),
                                    cancel.clone(),
                                    if resume {
                                        Admission::Resume
                                    } else {
                                        Admission::Queued
                                    },
                                )
                                .await;
                            match prepared {
                                Ok(run) => DriverOutcome::Turn(run_agent_command(run).await),
                                Err(error) => DriverOutcome::Settled((
                                    false,
                                    (!cancel.is_cancelled()).then(|| error.to_string()),
                                )),
                            }
                        }
                    };
                    // A failed Turn pauses the queue without a queue-level error,
                    // as before — its reason rides only the terminal event's
                    // internal diagnostic field.
                    let (success, error, turn_end) = match outcome {
                        DriverOutcome::Turn(end) => (
                            matches!(end, crate::agent::TurnEnd::Succeeded),
                            None,
                            Some(end),
                        ),
                        DriverOutcome::Settled((success, error)) => (success, error, None),
                    };
                    // The goal loop's view of this settle (ADR-goal-mode-verified-loop-at-turn-settle),
                    // captured before the terminal-event block moves
                    // `turn_end`: a real Turn's outcome, or a Message item's
                    // admission failure (the model or credential is gone) —
                    // a manual Compaction's failure on the same
                    // `DriverOutcome::Settled` path never reaches the goal.
                    let goal_turn = turn_end.as_ref().map(|end| match end {
                        crate::agent::TurnEnd::Succeeded => crate::goal::SettledTurn::Succeeded,
                        crate::agent::TurnEnd::Failed { .. } => crate::goal::SettledTurn::Failed,
                        crate::agent::TurnEnd::Interrupted => crate::goal::SettledTurn::Interrupted,
                    });
                    let goal_admission_error =
                        if turn_end.is_none() && !success && kind != PendingKind::Compact {
                            error.clone()
                        } else {
                            None
                        };
                    // Wait for the heartbeat to stop before publishing the final
                    // status so a last tick cannot revive an idle session.
                    heartbeat_stop.cancel();
                    let _ = (&mut heartbeat).await;
                    let started = worker_chat
                        .queue
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .record
                        .started
                        .is_some();
                    let persistence_error = worker_chat
                        .persistence_error
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    let settled = {
                        let mut queue = worker_chat.queue.lock().unwrap_or_else(|e| e.into_inner());
                        *worker_chat.cancel.lock().unwrap_or_else(|e| e.into_inner()) = None;
                        // The iteration settles the queue only if the picked head
                        // reached its admission checkpoint. A delete that removed it
                        // mid-prep leaves no run to finish: keep the winning
                        // mutation's state and consider the next head directly.
                        let vanished = !started
                            && queue
                                .record
                                .pending
                                .iter()
                                .all(|m| m.message_id != picked_id);
                        if !vanished && !worker_chat.is_removed() && !queue.unreadable {
                            // The real Turn is over before its settled queue
                            // becomes observable (ADR-turn-change-sets-and-review): freeze the change
                            // set's phase first, so no reader sees an idle queue
                            // beside a live change set. The captured content
                            // follows in `finish`.
                            if turn_end.is_some() {
                                service
                                    .turn_changes
                                    .settle(&worker_chat.chat_id, &picked_id);
                            }
                            let finish_success =
                                (success || cancel.is_cancelled()) && persistence_error.is_none();
                            let goal_phase = goal_generation.as_deref().and_then(|generation| {
                                crate::goal::settlement_phase(
                                    &worker_chat,
                                    &queue,
                                    generation,
                                    goal_turn.as_ref(),
                                    finish_success,
                                )
                            });
                            // Stop already changed the pause state. A subsequent
                            // Continue must survive the canceled Turn's cleanup.
                            let finished = queue.finish(
                                finish_success,
                                // This attempt's own failure is the settle's
                                // cause, never a stale stand-in; a persist
                                // error from this same Turn is the storage
                                // failure that failed it.
                                error,
                                persistence_error.clone(),
                                goal_phase,
                            );
                            if finished.is_ok()
                                && persistence_error.is_none()
                                && matches!(goal_turn, Some(crate::goal::SettledTurn::Succeeded))
                                && let Some(generation) = goal_generation.as_deref()
                            {
                                crate::goal::prepare_verifier(
                                    &worker_chat,
                                    &mut queue,
                                    generation,
                                    &picked_id,
                                );
                            }
                            Some(finished)
                        } else {
                            None
                        }
                        // The guard is not `Send`: it drops here, before the
                        // change-set capture below awaits.
                    };
                    if started {
                        // A failed or interrupted Compaction settles Idle like a
                        // successful one: it was never a Turn, so there is no
                        // errored Turn to report — the pause and the Transcript
                        // notice carry the failure.
                        service.runtime.set_session(
                            &worker_chat.chat_id,
                            if kind == PendingKind::Compact || success || cancel.is_cancelled() {
                                SessionStatus::Idle
                            } else {
                                SessionStatus::Errored
                            },
                        );
                    }
                    // A settled real Turn freezes its final change set now,
                    // whether or not the terminal event's durable gate below
                    // passes. A capture failure never fails the Turn.
                    let final_change_set = if turn_end.is_some() && settled.is_some() {
                        // The frozen set persists before anything publishes it
                        // (ADR-turn-change-sets-and-review ticket 02): the terminal event carries a
                        // change set only once its record is durable, so
                        // history survives restarts and later edits. Also
                        // best-effort — a failed write costs the payload, never
                        // the Turn.
                        service
                            .settle_turn_change_set(&worker_chat.chat_id, &picked_id)
                            .await
                    } else {
                        None
                    };
                    // The goal verifier reads the same frozen set (ADR-goal-mode-verified-loop-at-turn-settle)
                    // — cloned before the terminal event takes the original.
                    let goal_change_set = final_change_set.clone();
                    // The usage ledger settles with the Turn: the round-trips
                    // buffered while it ran land as ONE batch append, stamped
                    // with the Turn's message id and outcome — after queue
                    // completion, fire-and-forget like the change set, never
                    // Turn correctness.
                    if let Some(end) = &turn_end {
                        crate::usage::settle_turn(
                            &worker_chat,
                            &picked_id,
                            crate::usage::TurnOutcome::of(end),
                        );
                    }
                    // The Turn terminal event (ADR-turn-completion-is-an-engine-owned-event): exactly one per real
                    // main-chat Turn, only AFTER Transcript and History settled
                    // and queue completion was durably recorded. A completion
                    // that could not be persisted keeps the queue/session error
                    // and emits nothing; failed conversation writes likewise
                    // leave the durable prerequisite false. Publishing is
                    // fire-and-forget — a closed or lagging consumer changes
                    // nothing about the settled Turn or the next queued item.
                    // When a change-set watcher holds the chat, the settled
                    // Turn's card must land before the queued message that
                    // follows: arm the signal the watcher fires once the final
                    // frame is out, and hold the next Turn on it after the
                    // terminal event publishes. With no watcher attached there
                    // is nobody to order against — nothing arms, and the queue
                    // drains without the grace.
                    let mut final_signal = None;
                    if let Some(end) = turn_end
                        && matches!(settled, Some(Ok(())))
                        && persistence_error.is_none()
                    {
                        final_signal = service
                            .turn_changes
                            .arm_final_signal(&worker_chat.chat_id, &picked_id)
                            .map(|signal| (signal, picked_id.clone()));
                        let (outcome, reason) = match end {
                            TurnEnd::Succeeded => (holt_rpc::turns::TurnOutcome::Succeeded, None),
                            TurnEnd::Failed { reason } => {
                                let details = {
                                    let transcript = worker_chat
                                        .transcript
                                        .read()
                                        .unwrap_or_else(|e| e.into_inner());
                                    transcript
                                        .iter()
                                        .rev()
                                        .take_while(|entry| !entry.starts_turn())
                                        .flat_map(|entry| entry.parts.iter().rev())
                                        .find_map(|part| match part {
                                            MessagePart::Error { details, .. } => details.clone(),
                                            _ => None,
                                        })
                                };
                                let details_json = details
                                    .as_ref()
                                    .and_then(|value| serde_json::to_string(value).ok());
                                tracing::warn!(
                                    target: "holt::agent",
                                    chat_id = %worker_chat.chat_id,
                                    message_id = %picked_id,
                                    %reason,
                                    details = details_json.as_deref().unwrap_or(""),
                                    "turn failed"
                                );
                                (holt_rpc::turns::TurnOutcome::Failed, Some(reason))
                            }
                            TurnEnd::Interrupted => {
                                (holt_rpc::turns::TurnOutcome::Interrupted, None)
                            }
                        };
                        // A Turn that ends on an unanswered question
                        // leaves its run waiting on the user.
                        service.settle_routine_run(
                            &worker_chat.chat_id,
                            match outcome {
                                holt_rpc::turns::TurnOutcome::Succeeded
                                    if crate::tools::ask_user::has_pending_question(
                                        &worker_chat,
                                    ) =>
                                {
                                    RunOutcome::Waiting
                                }
                                holt_rpc::turns::TurnOutcome::Succeeded => RunOutcome::Succeeded,
                                holt_rpc::turns::TurnOutcome::Failed => RunOutcome::Failed,
                                holt_rpc::turns::TurnOutcome::Interrupted => {
                                    RunOutcome::Interrupted
                                }
                            },
                        );
                        service.turn_events.publish(TurnTerminalEvent {
                            event_id: uuid::Uuid::new_v4().to_string(),
                            chat_id: worker_chat.chat_id.clone(),
                            message_id: picked_id,
                            outcome,
                            finished_at: chrono::Utc::now().timestamp_millis(),
                            internal_reason: reason,
                            change_set: final_change_set,
                        });
                    }
                    // Hold the next queued Turn until the settled card is on its
                    // way to the UI. The signal fires once a watcher emitted the
                    // final frame; the bounded grace only ever covers a watcher
                    // that lagged or died mid-emit.
                    if let Some((signal, message_id)) = final_signal {
                        let _ =
                            tokio::time::timeout(FINAL_FRAME_WATCH_GRACE, signal.notified()).await;
                        service
                            .turn_changes
                            .clear_final_signal(&worker_chat.chat_id, &message_id);
                    }
                    // The goal loop (ADR-goal-mode-verified-loop-at-turn-settle): after the settled card's frame
                    // grace, still inside the iteration, so a continuation can
                    // never race the next admission and the verdict's Notice
                    // never overtakes the Turn's own card. Bounded and
                    // interruptible through the Goal controls after the
                    // Turn's token is cleared. `catch_unwind` covers a panic.
                    if let Some(mut goal_turn) = goal_turn {
                        if settled.as_ref().is_none_or(Result::is_err)
                            || persistence_error.is_some()
                        {
                            goal_turn = crate::goal::SettledTurn::Failed;
                        }
                        crate::goal::after_turn_settled(
                            &service,
                            &worker_chat,
                            goal_generation.as_deref(),
                            &picked,
                            goal_turn,
                            goal_change_set.as_ref(),
                        )
                        .await;
                    } else if let Some(admission_error) = goal_admission_error {
                        crate::goal::after_admission_failure(
                            &service,
                            &worker_chat,
                            goal_generation.as_deref(),
                            &admission_error,
                        );
                    }
                });
                if let Err(payload) = iteration.catch_unwind().await {
                    let detail = panic_detail(&*payload);
                    tracing::error!(
                        target: "holt::queue",
                        chat_id = %worker_chat.chat_id,
                        message_id = %picked,
                        detail = %detail,
                        "queue driver iteration panicked; settling the Turn as failed"
                    );
                    // The unwound iteration may have died before its own
                    // heartbeat stop; cancel and join are idempotent.
                    heartbeat_stop.cancel();
                    let _ = (&mut heartbeat).await;
                    let started = {
                        let mut queue = worker_chat.queue.lock().unwrap_or_else(|e| e.into_inner());
                        *worker_chat.cancel.lock().unwrap_or_else(|e| e.into_inner()) = None;
                        let started = queue.record.started.is_some();
                        let vanished =
                            !started && queue.record.pending.iter().all(|m| m.message_id != picked);
                        if !vanished && !worker_chat.is_removed() && !queue.unreadable {
                            // The panic detail is this attempt's cause — a
                            // persist error from the same Turn must not
                            // stand in for it (issue #16).
                            finish_panicked_turn(&mut queue, goal_generation.as_deref(), &detail);
                        }
                        started
                        // The guard is not `Send`: it drops with the block,
                        // before the goal hook below awaits.
                    };
                    if started {
                        // A panicking iteration never reaches the run loop's own
                        // error settle, so its detail lands on the conversation
                        // here — where a Turn failure lives, never on the queue
                        // frame (ADR-storage-errors-surface-outside-the-queue).
                        if !worker_chat.is_removed() {
                            crate::decode::push_system_part(
                                &worker_chat,
                                &service.engine_info.device_id,
                                format!("{picked}-panic-error"),
                                MessagePart::Error {
                                    id: "e0".into(),
                                    message: format!("internal error: {detail}"),
                                    details: None,
                                },
                            );
                            service.runtime.publish_chats();
                        }
                        service.runtime.set_session(
                            &worker_chat.chat_id,
                            if kind == PendingKind::Compact || cancel.is_cancelled() {
                                SessionStatus::Idle
                            } else {
                                SessionStatus::Errored
                            },
                        );
                    }
                    // A panicked iteration is a failed Turn for the goal loop
                    // (ADR-goal-mode-verified-loop-at-turn-settle): pause the goal rather than leave it active
                    // with nothing queued. Last, so a goal-hook panic of its
                    // own cannot preempt the queue settle above.
                    crate::goal::after_turn_settled(
                        &service,
                        &worker_chat,
                        goal_generation.as_deref(),
                        &picked,
                        crate::goal::SettledTurn::Failed,
                        None,
                    )
                    .await;
                }
                {
                    let mut queue = worker_chat.queue.lock().unwrap_or_else(|e| e.into_inner());
                    worker_chat
                        .goal_check_cancel
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take();
                    queue.finish_driver();
                }
                // Main-timeline records that settled while this Turn ran but
                // reached no round boundary start one follow-up main Turn
                // now that the channel is empty (task 31).
                service
                    .continue_main_after_timeline(&worker_chat.chat_id)
                    .await;
            }
        });
        chat.track_task(&task);
    }
}

/// Settle the panic path through the same frame transition as an ordinary
/// failed Turn, before the Goal's durable pause is applied.
fn finish_panicked_turn(queue: &mut Queue, goal_generation: Option<&str>, detail: &str) {
    let _ = queue.finish(
        false,
        Some(format!("internal error: {detail}")),
        None,
        goal_generation.map(|_| GoalActivityPhase::Stopping),
    );
}

/// Recover a panic payload's text for the settle path. The GUI app discards
/// stderr, so without this a driver panic leaves no trace anywhere.
fn panic_detail(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(prompt: &str, model: &str) -> RunRequest {
        serde_json::from_value(serde_json::json!({
            "prompt": prompt,
            "provider": "openai",
            "model": model,
            "reasoning": "high",
            "cwd": "/tmp/project",
        }))
        .expect("run request")
    }

    fn enqueue_ordinary(queue: &mut Queue, prompt: &str, model: &str, message_id: &str) {
        queue
            .enqueue(
                request(prompt, model),
                message_id.into(),
                PendingKind::Ordinary,
                None,
                None,
                false,
            )
            .expect("enqueue");
    }

    fn queue_with_pending() -> (Queue, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut queue = Queue::load(dir.path(), "chat-1");
        enqueue_ordinary(&mut queue, "B", "openai/gpt-5.4", "m-b");
        enqueue_ordinary(&mut queue, "C", "openai/gpt-5.4-mini", "m-c");
        (queue, dir)
    }

    #[test]
    fn timeline_followup_stays_internal_in_a_reopened_paused_queue() {
        let dir = tempfile::tempdir().unwrap();
        let mut queue = Queue::load(dir.path(), "chat");
        let id = format!("{}1", holt_proto::TIMELINE_FOLLOWUP_PREFIX);
        enqueue_ordinary(&mut queue, "", "openai/gpt-5.4", &id);
        drop(queue);

        let mut queue = Queue::load(dir.path(), "chat");
        let snapshot = queue.snapshot();
        assert!(snapshot.paused);
        let item = &snapshot.pending[0];
        assert!(item.is_timeline_followup());
        assert!(item.request.prompt.is_empty());
        assert!(!crate::orchestration::timeline::model_prompt(item).is_empty());
        assert!(queue.edit(&id, "replacement".into()).is_err());
        let entry = turn_entry(item, vec![], 42, "device");
        assert!(entry.starts_turn());
        assert_eq!(entry.role, holt_doc::MessageRole::System);
        assert!(entry.parts.is_empty());
    }

    #[test]
    fn clear_pending_sweeps_every_waiting_shape_and_lifts_a_clean_pause() {
        let (mut queue, _dir) = queue_with_pending();
        queue.pause(true).expect("pause");
        queue.clear_pending_for_rewind().expect("clear");
        let snapshot = queue.snapshot();
        assert!(snapshot.pending.is_empty());
        assert!(!snapshot.paused, "nothing left to protect");
        assert!(snapshot.active_message_id.is_none());

        // A started item keeps the pause: execution still owns the channel,
        // and the sweep must never touch it.
        let (mut queue, _dir) = queue_with_pending();
        queue.start("m-b", 1).expect("start");
        queue.pause(true).expect("pause");
        queue.clear_pending_for_rewind().expect("clear");
        let snapshot = queue.snapshot();
        assert!(snapshot.pending.is_empty(), "only the waiting items go");
        assert_eq!(snapshot.active_message_id.as_deref(), Some("m-b"));
        assert!(snapshot.paused, "the running Turn's park stands");
    }

    #[test]
    fn edit_changes_only_the_body() {
        let (mut queue, _dir) = queue_with_pending();
        let before = queue.record.pending[0].clone();
        queue.edit("m-b", "B edited".into()).expect("edit");
        let after = queue.record.pending[0].clone();
        assert_eq!(after.request.prompt, "B edited");
        assert_eq!(after.message_id, before.message_id);
        assert_eq!(after.submitted_at, before.submitted_at);
        assert_eq!(after.request.model, before.request.model);
        assert_eq!(after.request.provider, before.request.provider);
        assert_eq!(after.request.reasoning, before.request.reasoning);
        assert_eq!(after.request.model_options, before.request.model_options);
        assert_eq!(queue.record.pending.len(), 2);
        assert_eq!(queue.record.pending[1].request.prompt, "C");
    }

    #[test]
    fn delete_removes_only_the_named_item_and_keeps_order() {
        let (mut queue, _dir) = queue_with_pending();
        queue.delete("m-b").expect("delete");
        assert_eq!(
            queue
                .record
                .pending
                .iter()
                .map(|m| m.message_id.as_str())
                .collect::<Vec<_>>(),
            ["m-c"]
        );
        // Deleting the tail works the same way.
        enqueue_ordinary(&mut queue, "D", "openai/gpt-5.4", "m-d");
        queue.delete("m-c").expect("delete tail");
        assert_eq!(
            queue
                .record
                .pending
                .iter()
                .map(|m| m.message_id.as_str())
                .collect::<Vec<_>>(),
            ["m-d"]
        );
    }

    #[test]
    fn reorder_moves_only_the_named_item_and_persists() {
        let (mut queue, dir) = queue_with_pending();
        enqueue_ordinary(&mut queue, "D", "openai/gpt-5.4", "m-d");
        queue.reorder("m-d", Some("m-b")).expect("reorder to head");
        assert_eq!(
            queue
                .record
                .pending
                .iter()
                .map(|m| m.message_id.as_str())
                .collect::<Vec<_>>(),
            ["m-d", "m-b", "m-c"]
        );
        queue.reorder("m-d", None).expect("reorder to tail");
        assert_eq!(
            queue
                .record
                .pending
                .iter()
                .map(|m| m.message_id.as_str())
                .collect::<Vec<_>>(),
            ["m-b", "m-c", "m-d"]
        );
        // The new order is durable, and a no-op drop commits nothing.
        assert_eq!(
            Queue::load(dir.path(), "chat-1")
                .snapshot()
                .pending
                .iter()
                .map(|m| m.message_id.as_str())
                .collect::<Vec<_>>(),
            ["m-b", "m-c", "m-d"]
        );
        assert!(queue.reorder("m-b", Some("m-c")).is_ok());
        assert_eq!(
            queue
                .record
                .pending
                .iter()
                .map(|m| m.message_id.as_str())
                .collect::<Vec<_>>(),
            ["m-b", "m-c", "m-d"]
        );
    }

    #[test]
    fn reorder_materializes_the_priority_order() {
        let (mut queue, _dir) = queue_with_pending();
        enqueue_ordinary(&mut queue, "D", "openai/gpt-5.4", "m-d");
        queue.promote("m-d").expect("promote");
        // Execution order is D, B, C; dragging B to the tail must leave both
        // the visible rows and the head in one order.
        queue.reorder("m-b", None).expect("reorder");
        assert_eq!(
            queue
                .record
                .pending
                .iter()
                .map(|m| m.message_id.as_str())
                .collect::<Vec<_>>(),
            ["m-d", "m-c", "m-b"]
        );
        assert!(queue.record.priority.is_empty());
        assert_eq!(
            queue.head().map(|item| item.message_id),
            Some("m-d".to_string())
        );
    }

    #[test]
    fn reorder_refuses_started_and_unknown_items() {
        let (mut queue, _dir) = queue_with_pending();
        queue.start("m-b", 1).unwrap();
        assert!(queue.reorder("m-b", None).is_err());
        assert!(queue.reorder("m-missing", None).is_err());
        assert!(queue.reorder("m-c", Some("m-missing")).is_err());
        assert_eq!(
            queue
                .record
                .pending
                .iter()
                .map(|m| m.message_id.as_str())
                .collect::<Vec<_>>(),
            ["m-c"]
        );
    }

    #[test]
    fn deleting_the_last_pending_item_clears_pause_and_priority() {
        let (mut queue, dir) = queue_with_pending();
        queue.pause(true).unwrap();
        queue.delete("m-b").unwrap();
        assert!(queue.snapshot().paused, "remaining work stays paused");
        queue.promote("m-c").unwrap();
        queue.delete("m-c").unwrap();
        assert!(!queue.snapshot().paused);
        assert!(queue.record.priority.is_empty());
        assert!(!queue.record.priority_only);
        assert!(!Queue::load(dir.path(), "chat-1").snapshot().paused);
        enqueue_ordinary(&mut queue, "hi", "openai/gpt-5.4", "m-hi");
        queue.start("m-hi", 1).unwrap();
        queue.finish(true, None, None, None).unwrap();
        assert!(
            !queue.snapshot().paused,
            "a deleted priority item must not re-pause the queue"
        );
    }

    #[test]
    fn deleting_the_last_pending_item_preserves_pause_during_execution() {
        let (mut queue, _dir) = queue_with_pending();
        queue.start("m-b", 1).unwrap();
        queue.pause(true).unwrap();
        queue.delete("m-c").unwrap();
        assert!(queue.snapshot().paused);
        assert_eq!(queue.snapshot().active_message_id.as_deref(), Some("m-b"));
        queue.finish(true, None, None, None).unwrap();
        // The delete itself must not lift the pause while m-b executes, but
        // once it settles with no work left and no queue-level error, the
        // clean-state invariant clears the pause (ADR-attended-sends-run-through-a-paused-queue).
        assert!(!queue.snapshot().paused);
    }

    #[test]
    fn deleting_the_last_pending_item_preserves_pause_after_a_queue_error() {
        let (mut queue, _dir) = queue_with_pending();
        queue.pause(true).unwrap();
        queue.delete("m-b").unwrap();
        queue.storage_error = Some("Could not save the message queue".into());
        queue.delete("m-c").unwrap();
        assert!(queue.snapshot().paused);
    }

    #[test]
    fn an_attended_send_runs_first_through_a_paused_queue_and_leaves_it_paused() {
        let (mut queue, _dir) = queue_with_pending();
        queue.pause(true).unwrap();
        queue.promote("m-b").unwrap();
        assert!(queue.snapshot().paused);

        // The user's fresh send is granted admission even though the queue
        // is paused: it runs ahead of the promoted m-b, and the queue
        // returns to its pause when it settles (ADR-attended-sends-run-through-a-paused-queue).
        queue
            .enqueue(
                request("fresh", "openai/gpt-5.4"),
                "m-fresh".into(),
                PendingKind::Ordinary,
                None,
                None,
                true,
            )
            .expect("attended enqueue");
        assert!(!queue.snapshot().paused, "the grant unblocks execution");
        assert_eq!(queue.snapshot().active_message_id, None);

        let started = queue
            .start("m-fresh", 1)
            .expect("the grant runs ahead of parked priority");
        assert_eq!(started.message.request.prompt, "fresh");
        queue.finish(true, None, None, None).expect("settle");

        assert!(queue.snapshot().paused, "the solo run re-pauses the queue");
        assert_eq!(
            queue
                .snapshot()
                .pending
                .iter()
                .map(|m| m.message_id.as_str())
                .collect::<Vec<_>>(),
            ["m-b", "m-c"],
            "parked items keep their order"
        );
        queue
            .start("m-b", 2)
            .expect_err("the pause still holds for parked items");
    }

    #[test]
    fn a_redelivered_pending_message_does_not_gain_a_grant() {
        let (mut queue, _dir) = queue_with_pending();
        queue.pause(true).unwrap();
        // A durable-delivery retry replays an already-accepted command
        // while the queue is parked: dedup answers Ok and grants nothing.
        queue
            .enqueue(
                request("C", "openai/gpt-5.4"),
                "m-c".into(),
                PendingKind::Ordinary,
                None,
                None,
                true,
            )
            .expect("redelivery");
        assert!(queue.snapshot().paused, "the retry must not unpause");
        queue
            .start("m-c", 1)
            .expect_err("a redelivered id is never an admission");
    }

    #[test]
    fn deleting_the_granted_message_revokes_the_grant() {
        let (mut queue, _dir) = queue_with_pending();
        queue.pause(true).unwrap();
        queue
            .enqueue(
                request("fresh", "openai/gpt-5.4"),
                "m-fresh".into(),
                PendingKind::Ordinary,
                None,
                None,
                true,
            )
            .expect("attended enqueue");
        queue.delete("m-fresh").expect("delete the granted message");
        // With the grant gone the queue serves its normal head again.
        let started = queue.start("m-b", 1).expect("normal head is runnable");
        assert_eq!(started.message.message_id, "m-b");
    }

    #[test]
    fn a_failed_settle_with_no_work_left_restores_a_clean_queue() {
        let (mut queue, _dir) = queue_with_pending();
        queue.delete("m-b").unwrap();
        queue.delete("m-c").unwrap();
        queue.pause(true).unwrap();
        queue
            .enqueue(
                request("fresh", "openai/gpt-5.4"),
                "m-fresh".into(),
                PendingKind::Ordinary,
                None,
                None,
                true,
            )
            .expect("attended enqueue");
        queue.start("m-fresh", 1).unwrap();
        queue
            .finish(false, None, None, None)
            .expect("failed settle");
        assert!(
            !queue.snapshot().paused,
            "nothing left to protect: the clean-state invariant outranks the failure pause"
        );
    }

    #[test]
    fn a_queue_level_error_keeps_the_pause_on_an_empty_settle() {
        let (mut queue, _dir) = queue_with_pending();
        queue.delete("m-b").unwrap();
        queue.delete("m-c").unwrap();
        queue.pause(true).unwrap();
        queue
            .enqueue(
                request("fresh", "openai/gpt-5.4"),
                "m-fresh".into(),
                PendingKind::Ordinary,
                None,
                None,
                true,
            )
            .expect("attended enqueue");
        queue.start("m-fresh", 1).unwrap();
        queue.storage_error = Some("Could not save the message queue".into());
        queue.finish(true, None, None, None).expect("settle");
        assert!(
            queue.snapshot().paused,
            "a queue-level error keeps the pause"
        );
    }

    #[test]
    fn a_saved_clean_queue_reloads_unpaused() {
        let (mut queue, dir) = queue_with_pending();
        queue.delete("m-b").unwrap();
        queue.delete("m-c").unwrap();
        // Residue: a pause persisted over an empty, error-free queue.
        queue.pause(true).unwrap();
        let reloaded = Queue::load(dir.path(), "chat-1");
        assert!(
            !reloaded.snapshot().paused,
            "a stale saved pause must not resurrect on a clean queue"
        );
    }

    #[test]
    fn recovering_a_started_item_with_no_work_left_restores_a_clean_queue() {
        let (mut queue, _dir) = queue_with_pending();
        queue.delete("m-b").unwrap();
        queue.delete("m-c").unwrap();
        queue.pause(true).unwrap();
        queue
            .enqueue(
                request("fresh", "openai/gpt-5.4"),
                "m-fresh".into(),
                PendingKind::Ordinary,
                None,
                None,
                true,
            )
            .expect("attended enqueue");
        queue.start("m-fresh", 1).unwrap();
        queue.pause(true).expect("Stop during the attended run");
        queue.recovered(None);
        assert!(
            !queue.snapshot().paused,
            "the recovered queue is settled, empty, and error-free: clean state"
        );
    }

    #[test]
    fn promoting_during_an_attended_run_preserves_the_solo_scope() {
        let (mut queue, _dir) = queue_with_pending();
        queue.pause(true).unwrap();
        queue
            .enqueue(
                request("fresh", "openai/gpt-5.4"),
                "m-fresh".into(),
                PendingKind::Ordinary,
                None,
                None,
                true,
            )
            .expect("attended enqueue");
        queue.start("m-fresh", 1).expect("the grant runs");
        assert!(!queue.snapshot().paused);

        // A Run now / Steer landing mid-attended-run must not downgrade the
        // single-run scope: when the interrupted-or-promoted work settles,
        // the queue still returns to its pause (ADR-attended-sends-run-through-a-paused-queue).
        queue.promote("m-b").expect("promote during the run");
        queue.finish(true, None, None, None).expect("settle");
        assert!(
            queue.snapshot().paused,
            "the solo scope survives a mid-run promotion"
        );
        assert_eq!(
            queue
                .snapshot()
                .pending
                .iter()
                .map(|m| m.message_id.as_str())
                .collect::<Vec<_>>(),
            ["m-b", "m-c"],
        );
    }

    #[test]
    fn start_hands_back_the_currently_stored_body() {
        let (mut queue, _dir) = queue_with_pending();
        queue.edit("m-b", "B edited".into()).expect("edit");
        let started = queue.start("m-b", 42).expect("start");
        assert_eq!(started.message.request.prompt, "B edited");
        assert_eq!(started.timestamp, 42);
        assert_eq!(started.message.message_id, "m-b");
        assert!(
            queue
                .record
                .pending
                .first()
                .is_some_and(|m| m.message_id == "m-c")
        );
    }

    #[test]
    fn mutations_answer_for_started_and_unknown_ids() {
        let (mut queue, _dir) = queue_with_pending();
        queue.start("m-b", 1).expect("start");
        let error = queue.edit("m-b", "nope".into()).unwrap_err();
        assert!(error.to_string().contains("already executing"), "{error}");
        let error = queue.delete("m-b").unwrap_err();
        assert!(error.to_string().contains("already executing"), "{error}");
        let error = queue.edit("m-zz", "nope".into()).unwrap_err();
        assert!(error.to_string().contains("no longer pending"), "{error}");
        let error = queue.delete("m-zz").unwrap_err();
        assert!(error.to_string().contains("no longer pending"), "{error}");
    }

    #[test]
    fn edits_and_deletions_survive_a_reload() {
        let (mut queue, dir) = queue_with_pending();
        queue.edit("m-c", "C edited".into()).expect("edit");
        queue.delete("m-b").expect("delete");
        let reloaded = Queue::load(dir.path(), "chat-1");
        assert_eq!(reloaded.record.pending.len(), 1);
        assert_eq!(reloaded.record.pending[0].message_id, "m-c");
        assert_eq!(reloaded.record.pending[0].request.prompt, "C edited");
        assert_eq!(
            reloaded.record.pending[0].request.model,
            "openai/gpt-5.4-mini"
        );
        assert!(reloaded.record.paused, "a non-empty queue restores paused");
    }

    fn queue_with_typed() -> (Queue, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut queue = Queue::load(dir.path(), "chat-1");
        queue
            .enqueue(
                request("", "openai/gpt-5.4"),
                "m-skill".into(),
                PendingKind::Skill,
                Some("grill".into()),
                Some("focus on the data layer".into()),
                false,
            )
            .expect("enqueue skill");
        queue
            .enqueue(
                request("", "openai/gpt-5.4"),
                "m-compact".into(),
                PendingKind::Compact,
                None,
                None,
                false,
            )
            .expect("enqueue compact");
        (queue, dir)
    }

    #[test]
    fn a_legacy_skill_item_migrates_into_a_mention_on_load() {
        let (queue, dir) = queue_with_typed();
        // The in-memory record still holds the legacy shape; loading
        // migrates it — the prompt becomes the mention text the new
        // admission path resolves (ADR-skill-invocation-is-an-inline-mention).
        let reloaded = Queue::load(dir.path(), "chat-1");
        assert_eq!(reloaded.record.pending.len(), 2);
        let skill = &reloaded.record.pending[0];
        assert_eq!(skill.kind, PendingKind::Ordinary);
        assert_eq!(skill.skill_name, None);
        assert_eq!(skill.extra_instructions, None);
        assert_eq!(skill.request.prompt, "$grill\n\nfocus on the data layer");
        // The compaction item passes through untouched.
        assert_eq!(reloaded.record.pending[1].kind, PendingKind::Compact);
        assert!(reloaded.record.paused, "a non-empty queue restores paused");
        let _ = queue;
    }

    #[test]
    fn an_ordinary_edit_still_requires_a_body() {
        let (mut queue, _dir) = queue_with_pending();
        assert!(queue.edit("m-b", "   ".into()).is_err());
        assert_eq!(queue.record.pending[0].request.prompt, "B");
    }

    #[test]
    fn a_compaction_has_no_edit_or_run_now_but_deletes() {
        let (mut queue, _dir) = queue_with_typed();
        let error = queue.edit("m-compact", "nope".into()).unwrap_err();
        assert!(error.to_string().contains("cannot be edited"), "{error}");
        let error = queue.promote("m-compact").unwrap_err();
        assert!(error.to_string().contains("cannot run now"), "{error}");
        // The skill ahead of it keeps its spot; the compaction deletes fine.
        queue.delete("m-compact").expect("delete compact");
        assert_eq!(queue.record.pending.len(), 1);
        assert_eq!(queue.record.pending[0].message_id, "m-skill");
    }

    #[test]
    fn a_skill_promotes_into_the_priority_order() {
        let (mut queue, _dir) = queue_with_typed();
        queue.promote("m-skill").expect("promote skill");
        assert_eq!(queue.record.priority, vec!["m-skill".to_string()]);
    }

    #[test]
    fn a_repeated_priority_enqueue_does_not_duplicate_the_item() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut queue = Queue::load(dir.path(), "chat-1");
        let req = request("now", "openai/gpt-5.4");
        queue
            .enqueue_priority(req.clone(), "m-now".into())
            .expect("enqueue");
        queue
            .enqueue_priority(req, "m-now".into())
            .expect("redelivery");
        assert_eq!(queue.snapshot().pending.len(), 1);
        assert_eq!(queue.record.priority, vec!["m-now".to_string()]);
    }

    fn working_goal() -> (Queue, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut queue = Queue::load(dir.path(), "chat-1");
        let generation = "generation-1".to_string();
        let goal = ChatGoalState {
            text: "ship it".into(),
            generation: Some(generation.clone()),
            name: None,
            steps: Vec::new(),
            status: GoalStatus::Active,
            iteration: 0,
            no_progress: 0,
            eval_failures: 0,
            started_at: chrono::Utc::now(),
            last_reason: None,
            objective_stated_at: None,
        };
        let work = Queue::goal_work(
            request("goal work", "openai/gpt-5.4"),
            "m-goal".into(),
            generation,
            None,
            String::new(),
        );
        queue
            .commit_goal(
                GoalRecord {
                    state: Some(goal),
                    ..GoalRecord::default()
                },
                Some(work.clone()),
                GoalQueueChange::Replace,
            )
            .expect("create goal");
        queue.begin_driver(&work, false);
        queue.start("m-goal", 1).expect("start goal");
        queue.driver_phase("m-goal", Some(GoalActivityPhase::Working));
        (queue, dir)
    }

    fn computed_goal_phase(
        queue: &Queue,
        chat: &ChatRuntime,
        outcome: crate::goal::SettledTurn,
        finish_success: bool,
    ) -> Option<GoalActivityPhase> {
        crate::goal::settlement_phase(chat, queue, "generation-1", Some(&outcome), finish_success)
    }

    #[test]
    fn finish_publishes_checking_with_the_successful_goal_settlement_frame() {
        let (mut queue, _dir) = working_goal();
        let phase = computed_goal_phase(
            &queue,
            &ChatRuntime::new(),
            crate::goal::SettledTurn::Succeeded,
            true,
        );
        queue.finish(true, None, None, phase).expect("settle goal");
        let frame = queue.tx.borrow().clone();
        assert!(frame["activeMessageId"].is_null(), "{frame}");
        assert_eq!(frame["goalActivity"]["phase"], "checking", "{frame}");
    }

    #[test]
    fn finish_publishes_stopping_for_failed_and_interrupted_goal_frames() {
        for (outcome, success, error) in [
            (
                crate::goal::SettledTurn::Failed,
                false,
                Some("failed".to_string()),
            ),
            (crate::goal::SettledTurn::Interrupted, true, None),
        ] {
            let (mut queue, _dir) = working_goal();
            let phase = computed_goal_phase(&queue, &ChatRuntime::new(), outcome, success);
            queue
                .finish(success, error, None, phase)
                .expect("settle goal");
            let frame = queue.tx.borrow().clone();
            assert!(frame["activeMessageId"].is_null(), "{frame}");
            assert_eq!(frame["goalActivity"]["phase"], "stopping", "{frame}");
        }
    }

    #[test]
    fn pending_question_computes_awaiting_answer_for_the_settlement_frame() {
        let (mut queue, _dir) = working_goal();
        let chat = ChatRuntime::new();
        chat.transcript
            .write()
            .unwrap()
            .push(holt_doc::SessionMessageEntry {
                id: "question-entry".into(),
                role: holt_doc::MessageRole::Assistant,
                parts: vec![MessagePart::QuestionCard {
                    id: "question".into(),
                    questions: vec![holt_doc::parts::CardQuestion {
                        question: "Continue?".into(),
                        options: vec!["yes".into(), "no".into()],
                    }],
                    answers: Vec::new(),
                    state: holt_doc::parts::ChoiceCardState::Pending,
                }],
                created_at: 0,
                device_id: "test-device".into(),
                status: None,
                continuation_of: None,
            });
        let phase = computed_goal_phase(&queue, &chat, crate::goal::SettledTurn::Succeeded, true);
        assert_eq!(phase, Some(GoalActivityPhase::AwaitingAnswer));

        queue.finish(true, None, None, phase).expect("settle goal");
        let frame = queue.tx.borrow().clone();
        assert!(frame["activeMessageId"].is_null(), "{frame}");
        assert_eq!(frame["goalActivity"]["phase"], "awaitingAnswer", "{frame}");
    }

    #[test]
    fn pending_goal_work_computes_queued_for_the_settlement_frame() {
        let (mut queue, _dir) = working_goal();
        let next = Queue::goal_work(
            request("next goal work", "openai/gpt-5.4"),
            "m-next".into(),
            "generation-1".into(),
            Some(holt_proto::GoalRoundKind::Retry),
            String::new(),
        );
        let record = queue.goal_record().cloned().expect("goal record");
        queue
            .commit_goal(record, Some(next), GoalQueueChange::Keep)
            .expect("queue pending goal work");
        let phase = computed_goal_phase(
            &queue,
            &ChatRuntime::new(),
            crate::goal::SettledTurn::Succeeded,
            true,
        );
        assert_eq!(phase, Some(GoalActivityPhase::Queued));

        queue.finish(true, None, None, phase).expect("settle goal");
        let frame = queue.tx.borrow().clone();
        assert!(frame["activeMessageId"].is_null(), "{frame}");
        assert_eq!(frame["goalActivity"]["phase"], "queued", "{frame}");
        assert_eq!(frame["pending"][0]["messageId"], "m-next", "{frame}");
    }

    #[test]
    fn a_failed_goal_finish_commit_never_leaves_the_frame_working() {
        let (mut queue, dir) = working_goal();
        let queue_path = dir.path().join("queues").join("chat-1.json");
        let saved_path = queue_path.with_extension("saved");
        std::fs::rename(&queue_path, &saved_path).expect("move queue aside");
        std::fs::create_dir(&queue_path).expect("break the completion target");

        queue
            .finish(true, None, None, Some(GoalActivityPhase::Checking))
            .expect_err("completion cannot replace a directory");
        let frame = queue.tx.borrow().clone();
        assert_eq!(frame["goalActivity"]["phase"], "stopping", "{frame}");
    }

    #[test]
    fn the_panic_finish_path_publishes_stopping_with_its_settlement_frame() {
        let (mut queue, _dir) = working_goal();
        finish_panicked_turn(&mut queue, Some("generation-1"), "injected panic");
        let frame = queue.tx.borrow().clone();
        assert!(frame["activeMessageId"].is_null(), "{frame}");
        assert_eq!(frame["goalActivity"]["phase"], "stopping", "{frame}");
        // The panic is the Turn's failure: it holds the pause but rides the
        // terminal event, never the queue frame
        // (ADR-storage-errors-surface-outside-the-queue).
        assert_eq!(frame["paused"], true, "{frame}");
        assert!(frame["error"].is_null(), "{frame}");
        assert!(frame["storageError"].is_null(), "{frame}");
    }

    #[test]
    fn workflow_requested_persists_through_enqueue_start_and_reload() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut queue = Queue::load(dir.path(), "chat-1");
        let mut wf = request(
            &format!("audit\n\n{}", holt_proto::WORKFLOW_BLOCK_HEADER),
            "openai/gpt-5.4",
        );
        wf.workflow_requested = true;
        queue
            .enqueue(wf, "m-wf".into(), PendingKind::Ordinary, None, None, false)
            .expect("enqueue workflow");
        let plain = request("plain task", "openai/gpt-5.4");
        queue
            .enqueue(
                plain,
                "m-plain".into(),
                PendingKind::Ordinary,
                None,
                None,
                false,
            )
            .expect("enqueue plain");

        let mut reloaded = Queue::load(dir.path(), "chat-1");
        assert!(reloaded.record.pending[0].request.workflow_requested);
        assert!(!reloaded.record.pending[1].request.workflow_requested);

        reloaded.pause(false).expect("unpause queue");
        reloaded.start("m-wf", 1).expect("start workflow");
        let reloaded = Queue::load(dir.path(), "chat-1");
        assert!(
            reloaded
                .record
                .started
                .as_ref()
                .expect("started workflow")
                .message
                .request
                .workflow_requested
        );
        assert!(!reloaded.record.pending[0].request.workflow_requested);
    }

    #[test]
    fn legacy_workflow_queue_migrates_ordinary_items_without_rewriting_plain_queues() {
        let dir = tempfile::tempdir().expect("temp dir");
        let queues_dir = dir.path().join("queues");
        std::fs::create_dir_all(&queues_dir).expect("queues dir");
        let marker = holt_proto::WORKFLOW_BLOCK_HEADER;

        // Legacy file carrying: pending /workflow, started /workflow, plain pending,
        // and a workflow_result whose body also contains the marker line.
        let legacy_path = queues_dir.join("chat-legacy.json");
        let legacy_json = serde_json::json!({
            "pending": [
                {
                    "messageId": "m-wf",
                    "request": {
                        "prompt": format!("audit\n\n{marker}"),
                        "provider": "openai",
                        "model": "openai/gpt-5.4",
                        "reasoning": null,
                        "cwd": "/tmp/project"
                    },
                    "kind": "ordinary",
                    "submittedAt": 1,
                    "error": null
                },
                {
                    "messageId": "m-plain",
                    "request": {
                        "prompt": "please use Workflow tool",
                        "provider": "openai",
                        "model": "openai/gpt-5.4",
                        "reasoning": null,
                        "cwd": "/tmp/project"
                    },
                    "kind": "ordinary",
                    "submittedAt": 2,
                    "error": null
                },
                {
                    "messageId": "m-report",
                    "request": {
                        "prompt": format!("Report:\n{marker}"),
                        "provider": "openai",
                        "model": "openai/gpt-5.4",
                        "reasoning": null,
                        "cwd": "/tmp/project"
                    },
                    "kind": "ordinary",
                    "workflowResult": { "name": "audit", "failed": false },
                    "submittedAt": 3,
                    "error": null
                }
            ],
            "started": {
                "message": {
                    "messageId": "m-started-wf",
                    "request": {
                        "prompt": format!("build\n\n{marker}"),
                        "provider": "openai",
                        "model": "openai/gpt-5.4",
                        "reasoning": null,
                        "cwd": "/tmp/project"
                    },
                    "kind": "ordinary",
                    "submittedAt": 0,
                    "error": null
                },
                "timestamp": 10
            },
            "accepted": ["m-started-wf", "m-wf", "m-plain", "m-report"],
            "paused": true
        });
        std::fs::write(&legacy_path, serde_json::to_vec(&legacy_json).unwrap()).expect("write");

        let loaded = Queue::load(dir.path(), "chat-legacy");
        assert!(loaded.storage_error.is_none(), "{:?}", loaded.storage_error);
        assert!(loaded.record.pending[0].request.workflow_requested);
        assert!(!loaded.record.pending[1].request.workflow_requested);
        assert!(!loaded.record.pending[2].request.workflow_requested);
        assert!(
            loaded
                .record
                .started
                .as_ref()
                .expect("started")
                .message
                .request
                .workflow_requested
        );

        let disk_after_first = std::fs::read(&legacy_path).expect("read migrated");
        let reloaded = Queue::load(dir.path(), "chat-legacy");
        assert_eq!(
            std::fs::read(&legacy_path).expect("read second"),
            disk_after_first,
            "second load must not rewrite an already-migrated queue"
        );
        assert!(reloaded.record.pending[0].request.workflow_requested);

        // Plain legacy queue (plus a workflow_result containing the marker) is never rewritten.
        let plain_path = queues_dir.join("chat-plain.json");
        let plain_bytes = br#"{"pending":[{"messageId":"m1","request":{"prompt":"ordinary please use workflow","provider":"openai","model":"openai/gpt-5.4","reasoning":null,"cwd":"/tmp"},"kind":"ordinary","submittedAt":1,"error":null},{"messageId":"m2","request":{"prompt":"Report:\nRun this task as a workflow: call the Workflow tool and orchestrate it with subagents.","provider":"openai","model":"openai/gpt-5.4","reasoning":null,"cwd":"/tmp"},"kind":"ordinary","workflowResult":{"name":"w","failed":false},"submittedAt":2,"error":null}],"started":null,"accepted":["m1","m2"],"paused":true}"#;
        std::fs::write(&plain_path, plain_bytes).expect("write plain");
        let plain_loaded = Queue::load(dir.path(), "chat-plain");
        assert!(
            plain_loaded.storage_error.is_none(),
            "{:?}",
            plain_loaded.storage_error
        );
        assert!(!plain_loaded.record.pending[0].request.workflow_requested);
        assert!(!plain_loaded.record.pending[1].request.workflow_requested);
        assert_eq!(
            std::fs::read(&plain_path).expect("read plain"),
            plain_bytes,
            "plain queue without legacy workflow items must keep exact bytes on disk"
        );
    }

    #[test]
    fn queue_edit_recomputes_workflow_requested_from_exact_marker_line() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut queue = Queue::load(dir.path(), "chat-1");
        let marker = holt_proto::WORKFLOW_BLOCK_HEADER;
        let mut wf = request(&format!("task one\n\n{marker}"), "openai/gpt-5.4");
        wf.workflow_requested = true;
        queue
            .enqueue(wf, "m-1".into(), PendingKind::Ordinary, None, None, false)
            .expect("enqueue");

        // Keeping the exact marker keeps authorization.
        queue
            .edit("m-1", format!("task two\n\n{marker}"))
            .expect("edit keeping marker");
        assert!(queue.record.pending[0].request.workflow_requested);
        assert!(
            Queue::load(dir.path(), "chat-1").record.pending[0]
                .request
                .workflow_requested
        );

        // Substring or quoted marker must revoke authorization.
        queue
            .edit("m-1", format!("> {marker}"))
            .expect("edit to quoted marker");
        assert!(!queue.record.pending[0].request.workflow_requested);

        queue
            .edit("m-1", format!("prefix {marker}"))
            .expect("edit to substring");
        assert!(!queue.record.pending[0].request.workflow_requested);

        // Removing the marker entirely revokes authorization.
        queue
            .edit("m-1", "just do this normally".into())
            .expect("edit removing marker");
        assert!(!queue.record.pending[0].request.workflow_requested);
        assert!(
            !Queue::load(dir.path(), "chat-1").record.pending[0]
                .request
                .workflow_requested
        );

        // Restoring the exact marker re-authorizes.
        queue
            .edit("m-1", format!("task three\n\n{marker}"))
            .expect("edit restoring marker");
        assert!(queue.record.pending[0].request.workflow_requested);
    }

    #[test]
    fn queue_edit_never_authorizes_workflow_reports_or_goal_continuations() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut queue = Queue::load(dir.path(), "chat-1");
        let prompt = format!("report\n\n{}", holt_proto::WORKFLOW_BLOCK_HEADER);
        queue
            .enqueue_workflow_result(
                request(&prompt, "openai/gpt-5.4"),
                "m-report".into(),
                holt_proto::WorkflowResultMark {
                    name: "audit".into(),
                    failed: true,
                },
            )
            .expect("queue report");
        queue.edit("m-report", prompt.clone()).expect("edit report");
        assert!(!queue.record.pending[0].request.workflow_requested);
        assert!(
            !Queue::load(dir.path(), "chat-1").record.pending[0]
                .request
                .workflow_requested
        );

        let continuation = Queue::goal_work(
            request(&prompt, "openai/gpt-5.4"),
            "m-goal".into(),
            "goal-1".into(),
            Some(holt_proto::GoalRoundKind::Retry),
            "retry".into(),
        );
        let continuation_id = continuation.message_id.clone();
        queue.record.pending.push(continuation);
        queue
            .edit(&continuation_id, prompt)
            .expect("edit goal continuation");
        assert!(
            queue
                .record
                .pending
                .iter()
                .find(|item| item.message_id == continuation_id)
                .is_some_and(|item| !item.request.workflow_requested)
        );
    }
}
