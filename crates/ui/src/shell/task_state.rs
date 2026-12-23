//! Task-watch state (dynamic-orchestration task 11): the task-collection
//! subscription a main chat keeps, and the message subscriptions a task
//! view keeps — the state the task tab (task 12) and the task list panel
//! (task 15) render from.
//!
//! The two subscriptions deliberately have different lifetimes:
//!
//! - the LIST follows the selected chat once its registry row exists: one
//!   `WatchChatTasks` subscription for the selected root, swapped on every
//!   selection change the way the primary transcript is (dropping the task
//!   cancels the engine-side stream). A just-created chat is selected before
//!   `createChat`, so its watch waits for the first `WatchChats` row and then
//!   retargets once; its latest frame caches PER ROOT, so switching back finds
//!   the list without waiting for the fresh opening frame, and a stale pump
//!   racing a newer selection is dropped by the generation guard — a late
//!   frame from chat A never lands in chat B's view;
//! - a VIEW (one task's messages) lives with the view that opened it:
//!   `watch_task_view` pins one `WatchTaskMessages` subscription per
//!   `(rootChatId, taskId)`, independent of the selection — the tab
//!   survives chat switches, and closing it drops that subscription alone,
//!   leaving the root list untouched.
//!
//! Both reuse the shared transcript frame contract (`holt_doc`): a full
//! reset first, then deltas over stable ids. The list's frames are full
//! snapshots that also carry a per-subscription `seq`: a stale or duplicate
//! seq is dropped in place, a GAP resubscribes (a lost frame's change may
//! never be re-sent); a view's delta desync (`apply_transcript_frame`
//! error) resubscribes for a fresh reset instead of stitching onto an
//! unreliable copy. Failures stay honest: loading is distinguishable from
//! a genuinely empty list, a real failure keeps its error while the watch
//! keeps retrying (the reconnect), and an old backend's `UnknownMethod`
//! retires the surface as unsupported instead of retrying forever — the
//! chat itself keeps working.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

const TIMELINE_FETCH_TIMEOUT: Duration = Duration::from_secs(15);

use gpui::{Context, Task};
use holt_doc::{SessionMessageEntry, TranscriptFrame};
use holt_rpc::methods;
use holt_rpc::orchestration::{
    TaskConflict, TaskListFrame, TaskListTask, TaskReportFields, TimelineIndexEntry,
    TimelineRecord, TimelineRecordStatus,
};

use crate::state::{AppState, EngineHandle};
use crate::watch_coordinator::{WatchCoordinator, WatchSupport};

use holt_rpc::orchestration::ContinuableLegacyDoc;

/// One open task view's identity: the root chat that owns the task and the
/// task itself. Frames are applied per key, never by selection.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct TaskViewKey {
    pub chat_id: String,
    pub task_id: String,
}

impl TaskViewKey {
    /// The one-string form a [`crate::transcript::Transcript`] override
    /// carries: `sub_transcript` keys stay plain doc ids, task views are
    /// `"chatId␀taskId"` — the separator is the NUL byte, which no id in
    /// either store can contain.
    pub(crate) fn encoded(&self) -> String {
        format!("{}\u{0}{}", self.chat_id, self.task_id)
    }

    /// Decode an override key back into its two halves; `None` for a plain
    /// subagent doc id (no separator).
    pub(crate) fn decode(key: &str) -> Option<Self> {
        let (chat_id, task_id) = key.split_once('\u{0}')?;
        Some(Self {
            chat_id: chat_id.to_string(),
            task_id: task_id.to_string(),
        })
    }
}

/// How one root chat's task list stands.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) enum TaskListStatus {
    /// The subscription is opening — no frame has landed. An empty list is
    /// never this: emptiness only exists once a frame names it.
    #[default]
    Loading,
    /// The opening frame (at least) landed. Zero rows is a genuinely empty
    /// list.
    Ready,
    /// The last subscription attempt failed (storage, transport). Any frame
    /// that landed earlier stays readable — an error never erases the rows,
    /// and it is never rendered as an empty list either. The watch keeps
    /// retrying; the next successful frame returns the list to
    /// [`TaskListStatus::Ready`].
    Failed(String),
    /// The engine does not serve the orchestration watches (an old
    /// backend): the new entries hide and the plain chat stands. Never
    /// retried for this attachment; the next attach asks again.
    Unsupported,
}

/// Whether one task row asks for the user's attention (the trigger's
/// badge): work in flight, a wait that only the user can lift, or an
/// unread result (task 15's stable event against the read cursor).
pub(crate) fn row_needs_attention(summary: &holt_proto::TaskSummary) -> bool {
    use holt_proto::{TaskPhase, TaskWaitReason};
    match summary.phase {
        TaskPhase::Running | TaskPhase::Stopping | TaskPhase::Reworking | TaskPhase::Reviewing => {
            true
        }
        TaskPhase::Waiting => matches!(
            summary.waiting_for,
            Some(TaskWaitReason::Approval | TaskWaitReason::User | TaskWaitReason::Conflict)
        ),
        _ => task_unread(summary),
    }
}

/// Whether the task's latest stable event sits past the user's read cursor
/// — an unread result or request (task 15). Rows from before the cursor
/// existed (no event recorded) never read as unread.
pub(crate) fn task_unread(summary: &holt_proto::TaskSummary) -> bool {
    match (&summary.event, &summary.read_cursor) {
        (Some(event), _) => summary.read_cursor.as_deref() != Some(event.id.as_str()),
        (None, _) => false,
    }
}

/// One root chat's cached list posture: the latest `WatchChatTasks` frame
/// plus the status it landed in.
#[derive(Debug, Default, Clone)]
pub(crate) struct RootTaskList {
    frame: Option<TaskListFrame>,
    status: TaskListStatus,
}

// The list posture's read surface is consumed by the task tab (task 12)
// and the task list section (task 15); a few accessors stay test-only
// until a section renders them — the scoped allow keeps the lib build
// warning-free without deleting the reads the tests pin.
#[allow(dead_code)]
impl RootTaskList {
    pub(crate) fn status(&self) -> &TaskListStatus {
        &self.status
    }

    /// The latest frame, when one has landed.
    pub(crate) fn frame(&self) -> Option<&TaskListFrame> {
        self.frame.as_ref()
    }

    /// Rows of the latest frame; empty before the first frame lands (that
    /// gap is what [`Self::is_loading`] distinguishes).
    pub(crate) fn tasks(&self) -> &[TaskListTask] {
        match &self.frame {
            Some(frame) => frame.tasks.as_slice(),
            None => &[],
        }
    }

    pub(crate) fn is_loading(&self) -> bool {
        self.status == TaskListStatus::Loading && self.frame.is_none()
    }

    pub(crate) fn is_ready(&self) -> bool {
        self.status == TaskListStatus::Ready && self.frame.is_some()
    }

    pub(crate) fn is_unsupported(&self) -> bool {
        self.status == TaskListStatus::Unsupported
    }

    /// Whether the engine has answered for this root one way or the other
    /// — a frame landed, or a real (storage/transport) failure stands.
    /// This is the gate the `/side` directive and the side-chat entries
    /// key on (task 14): an old backend (`Unsupported`) and a list still
    /// opening (`Loading`, nothing heard yet) both leave the surface off,
    /// so an ordinary send is never intercepted on a promise.
    pub(crate) fn serves_tasks(&self) -> bool {
        match &self.status {
            TaskListStatus::Ready | TaskListStatus::Failed(_) => true,
            TaskListStatus::Loading | TaskListStatus::Unsupported => false,
        }
    }

    /// The standing failure's message, when the last attempt failed.
    pub(crate) fn error(&self) -> Option<&str> {
        match &self.status {
            TaskListStatus::Failed(error) => Some(error),
            _ => None,
        }
    }
}

/// One task view's message state: the copy of the task's merged (prefix +
/// own) transcript, whether its opening reset landed, and how its
/// subscription stands.
#[allow(dead_code)]
#[derive(Debug, Default, Clone)]
pub(crate) struct TaskView {
    entries: Vec<SessionMessageEntry>,
    /// The view's opening reset landed — an empty transcript is now a fact,
    /// not the pre-replay gap.
    ready: bool,
    /// The subscription generation this copy belongs to: the pump whose
    /// generation differs is a stale one (the view was closed and even
    /// reopened since) and must not write.
    generation: u64,
    /// The last failed subscription attempt's message, while one stands.
    /// Cleared when a fresh reset lands. A failure never clears `entries` —
    /// the rows seen so far stay readable beside the error.
    error: Option<String>,
    /// The engine does not serve the message watch (an old backend): the
    /// view retires as unsupported for this attachment.
    unsupported: bool,
}

#[allow(dead_code)]
impl TaskView {
    pub(crate) fn entries(&self) -> &[SessionMessageEntry] {
        &self.entries
    }

    pub(crate) fn is_ready(&self) -> bool {
        self.ready
    }

    /// The subscription is opening — no reset yet and nothing has failed.
    pub(crate) fn is_loading(&self) -> bool {
        !self.ready && self.error.is_none() && !self.unsupported
    }

    pub(crate) fn is_unsupported(&self) -> bool {
        self.unsupported
    }

    pub(crate) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }
}

/// One main-timeline record's fetched body (task 31/32): the busy-time
/// exchange or report text read by record id through `GetTaskReport`, plus
/// a report's structured fields when the record points at one.
#[derive(Debug, Clone)]
pub(crate) struct TimelineView {
    pub(crate) record: TimelineRecord,
    pub(crate) report: Option<TaskReportFields>,
}

/// All task-watch state: the selected chat's list subscription and cache,
/// plus every open task view.
///
/// The read accessors below (and with them several fields) have no
/// production reader yet — the task tab (task 12) and the task list panel
/// (task 15) read them; until those slices land only the tests do. This
/// scoped allow is the same seam marker the previous slices carried;
/// removing it breaks `cargo clippy -- -D warnings` on the lib build.
#[allow(dead_code)]
#[derive(Default)]
pub(crate) struct TaskWatchState {
    /// Latest known list posture per root chat. Survives chat switches (the
    /// cache is what makes "switch back and find the tasks" instant) and
    /// panel closes; cleared only with the engine runtime.
    lists: HashMap<String, RootTaskList>,
    /// Identifies the active list subscription. The selected chat id alone
    /// cannot distinguish an old A watcher from a new A watcher after an
    /// A→B→A switch; the generation does.
    list_generation: u64,
    /// The current list watch task. Dropped (cancelling the engine-side
    /// stream) and respawned on every selection change and re-attach.
    list_task: Option<Task<()>>,
    /// Open task views keyed by (root chat, task).
    views: HashMap<TaskViewKey, TaskView>,
    /// Mint for view generations — monotonic across open/close cycles, so a
    /// stale pump of a closed view can never answer for the reopened one.
    next_view_generation: u64,
    /// One watch task per open view (single-flight per key). Dropping a
    /// task cancels the engine-side stream; closing a view MUST go through
    /// [`AppState::unwatch_task_view`].
    view_tasks: HashMap<TaskViewKey, Task<()>>,
    /// Fetched main-timeline bodies keyed by `(root chat id, record id)`.
    /// Frames carry the index only; the body arrives from `GetTaskReport`
    /// and is replaced by id, so reconnect/late/out-of-order frames merge
    /// without duplicating rows.
    timeline_bodies: HashMap<(String, String), TimelineView>,
    /// Active `GetTaskReport` fetches keyed by `(root chat id, record id)`.
    /// Stores `(expected index entry, list generation, task)` so duplicate
    /// frames share one in-flight request, newer index entries supersede and
    /// cancel stale ones, completed/failed fetches clear themselves for retry,
    /// and watch teardown drops every pending request.
    timeline_fetches: HashMap<(String, String), (TimelineIndexEntry, u64, Task<()>)>,
}

impl TaskWatchState {
    /// A root's cached list posture; `None` before the watch's first write —
    /// the same posture as a `Loading` list (the subscription is opening).
    /// The task list panel (task 15) and the task tabs read it.
    pub(crate) fn root_list(&self, chat_id: &str) -> Option<&RootTaskList> {
        self.lists.get(chat_id)
    }

    /// An open view's message state; `None` when no view is pinned for the
    /// task. The task tab (task 12) reads it.
    pub(crate) fn task_view(&self, chat_id: &str, task_id: &str) -> Option<&TaskView> {
        let key = TaskViewKey {
            chat_id: chat_id.to_string(),
            task_id: task_id.to_string(),
        };
        self.views.get(&key)
    }

    /// The root's undecided conflict cards the latest frame carries
    /// (task 22) — none before a frame lands. The task list's rows and a
    /// task tab's controls strip (task 23) read them.
    pub(crate) fn conflicts(&self, chat_id: &str) -> &[TaskConflict] {
        self.root_list(chat_id)
            .and_then(RootTaskList::frame)
            .map_or(&[], |frame| frame.conflicts.as_slice())
    }

    /// One task's row out of the cached list frame — the record's phase,
    /// waiting reason, revision, and spend the tab renders and commands
    /// carry. `None` before the frame lands or while the task is absent
    /// from it.
    #[allow(dead_code)]
    pub(crate) fn task_row(&self, chat_id: &str, task_id: &str) -> Option<&TaskListTask> {
        self.root_list(chat_id)?
            .tasks()
            .iter()
            .find(|row| row.summary.task_id == task_id)
    }

    /// The latest timeline index for one root (metadata only, ordered by
    /// seq), empty before a frame lands.
    pub(crate) fn timeline_index(&self, chat_id: &str) -> &[TimelineIndexEntry] {
        self.root_list(chat_id)
            .and_then(RootTaskList::frame)
            .map_or(&[], |frame| frame.timeline.as_slice())
    }

    /// One fetched timeline body, if its `GetTaskReport` answer has landed.
    pub(crate) fn timeline_body(&self, chat_id: &str, record_id: &str) -> Option<&TimelineView> {
        self.timeline_bodies
            .get(&(chat_id.to_string(), record_id.to_string()))
    }

    /// Every fetched timeline body for one root, ordered by the frame index
    /// (records not in the current index are hidden — an independent
    /// discussion's stale cached body never renders).
    pub(crate) fn timeline_views(&self, chat_id: &str) -> Vec<&TimelineView> {
        self.timeline_index(chat_id)
            .iter()
            .filter_map(|entry| self.timeline_body(chat_id, &entry.id))
            .collect()
    }

    pub(crate) fn insert_timeline_view(
        &mut self,
        chat_id: &str,
        record_id: String,
        view: TimelineView,
    ) {
        self.timeline_bodies
            .insert((chat_id.to_string(), record_id), view);
    }

    /// Records whose body is absent or whose index metadata moved past the
    /// cached copy need a fresh `GetTaskReport` read.
    pub(crate) fn timeline_fetch_targets(
        &self,
        chat_id: &str,
        entries: &[TimelineIndexEntry],
    ) -> Vec<TimelineIndexEntry> {
        entries
            .iter()
            .filter(|entry| match self.timeline_body(chat_id, &entry.id) {
                None => true,
                Some(view) => &TimelineIndexEntry::from(&view.record) != *entry,
            })
            .cloned()
            .collect()
    }

    /// How many of the root's tasks ask for the user's attention right now
    /// — the badge on the side-chat trigger (task 15): tasks running or
    /// stopping, tasks waiting on the user (an approval, a question, a
    /// conflict, a decision), and tasks with an unread result. Zero for a
    /// list nothing has landed for.
    pub(crate) fn attention_count(&self, chat_id: &str) -> Option<u32> {
        let list = self.root_list(chat_id)?;
        Some(
            list.tasks()
                .iter()
                .filter(|row| !row.summary.archived)
                .filter(|row| row_needs_attention(&row.summary))
                .count() as u32,
        )
    }

    /// Whether side chats are offered for `chat_id`: the engine answered
    /// for that root's task list (task 14's gate — see
    /// [`RootTaskList::serves_tasks`]).
    pub(crate) fn side_chats_supported(&self, chat_id: &str) -> bool {
        self.root_list(chat_id)
            .is_some_and(RootTaskList::serves_tasks)
    }

    /// The continuation entry a finished child document carries in the
    /// cached list frame — the engine-verified continue affordance (its
    /// role, ceiling, and the bound task when one exists). `None` for a
    /// record the engine does not offer: scripted, structured, running, and
    /// unprovable records stay read-only.
    #[allow(dead_code)]
    pub(crate) fn continuable_doc(
        &self,
        chat_id: &str,
        doc_id: &str,
    ) -> Option<&ContinuableLegacyDoc> {
        self.root_list(chat_id)?
            .frame()?
            .continuable
            .iter()
            .find(|entry| entry.doc_id == doc_id)
    }

    /// The root's list entry, created (Loading) on first write.
    fn list_mut(&mut self, chat_id: &str) -> &mut RootTaskList {
        self.lists.entry(chat_id.to_string()).or_default()
    }

    /// Drop the active list watch: the selection is gone (its chat vanished
    /// or the selection cleared). The generation bumps so a stale pump can
    /// never answer for a later retarget.
    pub(crate) fn drop_list_watch(&mut self) {
        self.list_generation = self.list_generation.wrapping_add(1);
        self.list_task = None;
        self.timeline_fetches.clear();
    }

    /// Clear everything: the engine runtime is being replaced, so no
    /// subscription or cached frame of the old one may survive into the
    /// new attachment.
    pub(crate) fn reset(&mut self) {
        self.lists.clear();
        self.drop_list_watch();
        self.views.clear();
        self.view_tasks.clear();
        self.timeline_bodies.clear();
        self.timeline_fetches.clear();
    }
}

impl AppState {
    fn spawn_timeline_fetches(
        &mut self,
        handle: &EngineHandle,
        chat_id: &str,
        generation: u64,
        targets: Vec<TimelineIndexEntry>,
        cx: &mut Context<Self>,
    ) {
        for entry in targets {
            let key = (chat_id.to_string(), entry.id.clone());
            if self
                .tasks
                .timeline_fetches
                .get(&key)
                .is_some_and(|(in_flight, fetch_gen, _)| {
                    *fetch_gen == generation && in_flight == &entry
                })
            {
                continue;
            }
            let handle = handle.clone();
            let chat_id = chat_id.to_string();
            let expected = entry.clone();
            let key_for_task = key.clone();
            let task = cx.spawn(async move |this, cx| {
                let response = crate::attachments::call_rpc_with_timeout(
                    &handle,
                    cx.background_executor(),
                    methods::GET_TASK_REPORT,
                    serde_json::json!({
                        "chatId": chat_id,
                        "recordId": expected.id,
                    }),
                    TIMELINE_FETCH_TIMEOUT,
                )
                .await;
                let parsed = match response {
                    Ok(value) => parse_timeline_view(value),
                    Err(err) => {
                        tracing::debug!(
                            %chat_id,
                            record_id = %expected.id,
                            error = %err,
                            "timeline body fetch failed; eligible for retry on later frame"
                        );
                        None
                    }
                };
                let _ = this.update(cx, |state, cx| {
                    let still_current =
                        state.tasks.timeline_fetches.get(&key_for_task).is_some_and(
                            |(in_flight, fetch_gen, _)| {
                                *fetch_gen == generation && in_flight == &expected
                            },
                        );
                    if !still_current {
                        return;
                    }
                    state.tasks.timeline_fetches.remove(&key_for_task);
                    if state.tasks.list_generation != generation {
                        return;
                    }
                    if !state
                        .tasks
                        .timeline_index(&chat_id)
                        .iter()
                        .any(|current| current == &expected)
                    {
                        return;
                    }
                    if let Some(view) = parsed
                        && view.record.id == expected.id
                    {
                        let record_id = view.record.id.clone();
                        state.tasks.insert_timeline_view(&chat_id, record_id, view);
                        cx.notify();
                    }
                });
            });
            self.tasks
                .timeline_fetches
                .insert(key, (entry, generation, task));
        }
    }

    /// Swap the task-list subscription to the selected chat: the previous
    /// watch is dropped (cancelling its engine-side stream), the generation
    /// bumps so any stale pump's in-flight frame is discarded, and a watch
    /// opens for the new selection once its registry row exists. A new chat
    /// selected before `createChat` therefore opens nothing until the chats
    /// watch applies its first row. The per-root cache is kept; the fresh
    /// subscription's opening frame replaces it.
    pub(crate) fn retarget_task_list_watch(&mut self, cx: &mut Context<Self>) {
        self.tasks.drop_list_watch();
        let Some(chat_id) = self.selected_chat.clone() else {
            cx.notify();
            return;
        };
        if !self.chats.iter().any(|chat| chat.id == chat_id) {
            cx.notify();
            return;
        }
        let Some(handle) = self.engine().cloned() else {
            cx.notify();
            return;
        };
        let generation = self.tasks.list_generation;
        self.tasks.list_task = Some(spawn_task_list_watch(cx, handle, chat_id, generation));
        cx.notify();
    }

    /// Pin one task's message subscription for a view (single-flight per
    /// key): a fresh Loading view takes a fresh generation, so a stale pump
    /// of an earlier view of the same task can never write into it. The
    /// task tab (task 12) calls this from its open path; until then only
    /// tests do.
    #[allow(dead_code)]
    pub(crate) fn watch_task_view(
        &mut self,
        chat_id: String,
        task_id: String,
        cx: &mut Context<Self>,
    ) {
        let key = TaskViewKey {
            chat_id: chat_id.clone(),
            task_id: task_id.clone(),
        };
        if self.tasks.view_tasks.contains_key(&key) {
            return;
        }
        let Some(handle) = self.engine().cloned() else {
            return;
        };
        self.tasks.next_view_generation = self.tasks.next_view_generation.wrapping_add(1);
        let generation = self.tasks.next_view_generation;
        self.tasks.views.insert(
            key.clone(),
            TaskView {
                generation,
                ..TaskView::default()
            },
        );
        let task = spawn_task_messages_watch(cx, handle, key.clone(), generation);
        self.tasks.view_tasks.insert(key, task);
        cx.notify();
    }

    /// A view closed: drop its subscription (the engine-side stream cancels
    /// with it) and its rows alone. The root list's subscription and cache
    /// are untouched — closing a task view never stops the list. The task
    /// tab (task 12) calls this from its close path; until then only tests
    /// do.
    #[allow(dead_code)]
    pub(crate) fn unwatch_task_view(&mut self, chat_id: &str, task_id: &str) {
        let key = TaskViewKey {
            chat_id: chat_id.to_string(),
            task_id: task_id.to_string(),
        };
        self.tasks.view_tasks.remove(&key);
        self.tasks.views.remove(&key);
    }

    /// The transcript rows behind an OVERRIDE key: a subagent doc's copy
    /// (plain doc id), or a task view's merged copy (`chatId␀taskId` —
    /// [`TaskViewKey::encoded`]). One accessor so a transcript override
    /// instance renders either source without knowing which store holds
    /// it; `sub_retry` keeps its plain-doc lookup (task streams carry no
    /// retry watch).
    pub(crate) fn override_transcript(&self, key: &str) -> &[SessionMessageEntry] {
        if let Some(rows) = self.sub_transcript_rows(key) {
            return rows;
        }
        if let Some(task_key) = TaskViewKey::decode(key)
            && let Some(view) = self.tasks.views.get(&task_key)
        {
            return &view.entries;
        }
        &[]
    }
}

/// The selected chat's `WatchChatTasks` watch. Outer loop: a subscribe
/// failure retries on a delay (keeping any last frame and the error —
/// never a silent downgrade to empty), an old backend's UnknownMethod
/// retires the surface as unsupported, and a malformed frame or a seq gap
/// resubscribes for a fresh snapshot. The task is dropped by
/// [`AppState::retarget_task_list_watch`] on the next selection change, so
/// retrying cannot outlive relevance.
/// Convert the root's fetched main-timeline views into synthetic transcript
/// entries with stable ids (`timeline:<recordId>:...`). Main transcript
/// rows keep their own ids; merging by id means a streaming main entry stays
/// the same row while busy Q&A and reports splice in beside it, and a
/// reconnect replaces by id instead of duplicating.
pub(crate) fn timeline_entries(
    views: &[&TimelineView],
    state: &AppState,
) -> Vec<SessionMessageEntry> {
    let mut entries = Vec::new();
    for view in views {
        let record = &view.record;
        let created_at = record.at;
        let device_id = state
            .local_device_id
            .clone()
            .unwrap_or_else(|| "local".to_string());
        let status = record.status;
        match record.kind {
            holt_rpc::orchestration::TimelineRecordKind::BusyReply => {
                if let Some(prompt) = &record.prompt {
                    let mut text = prompt.clone();
                    if record.supersedes.is_some() {
                        text.push_str("\n\n");
                        text.push_str(&crate::i18n::t!(
                            "conversation_transcript.timeline.superseded"
                        ));
                    }
                    entries.push(SessionMessageEntry {
                        id: format!("timeline:{}:user", record.id),
                        role: holt_doc::MessageRole::User,
                        parts: vec![holt_doc::MessagePart::Text {
                            id: "t0".into(),
                            text,
                        }],
                        created_at,
                        device_id: device_id.clone(),
                        status: None,
                        continuation_of: None,
                    });
                }
                let reply_id = format!("timeline:{}:reply", record.id);
                let part = match status {
                    TimelineRecordStatus::Pending => holt_doc::MessagePart::Notice {
                        id: "n0".into(),
                        message: crate::i18n::t!(
                            "conversation_transcript.timeline.waiting_busy_reply"
                        )
                        .into_owned(),
                        goal: None,
                    },
                    TimelineRecordStatus::Failed => holt_doc::MessagePart::Error {
                        details: None,
                        id: "e0".into(),
                        message: format!(
                            "{} {}",
                            crate::i18n::t!("conversation_transcript.timeline.busy_reply_failed"),
                            record.error.clone().unwrap_or_default()
                        ),
                    },
                    TimelineRecordStatus::Completed | TimelineRecordStatus::Superseded => {
                        let mut text = record.answer.clone().unwrap_or_default();
                        if !record.actions.is_empty() {
                            text.push_str("\n\n");
                            text.push_str(&crate::i18n::t!(
                                "conversation_transcript.timeline.actions_taken"
                            ));
                            for action in &record.actions {
                                text.push_str(&format!(
                                    "\n- `{}`: {}",
                                    action.tool, action.summary
                                ));
                                if let Some(task_id) = &action.task_id {
                                    text.push_str(&format!(" ({task_id})"));
                                }
                            }
                        }
                        holt_doc::MessagePart::Text {
                            id: "t0".into(),
                            text,
                        }
                    }
                };
                entries.push(SessionMessageEntry {
                    id: reply_id,
                    role: holt_doc::MessageRole::Assistant,
                    parts: vec![part],
                    created_at: created_at.saturating_add(1),
                    device_id: device_id.clone(),
                    status: Some(if status == TimelineRecordStatus::Pending {
                        holt_doc::MessageStatus::Streaming
                    } else {
                        holt_doc::MessageStatus::Complete
                    }),
                    continuation_of: None,
                });
            }
            holt_rpc::orchestration::TimelineRecordKind::TaskReport
            | holt_rpc::orchestration::TimelineRecordKind::OverallCheck => {
                let mut text = record.answer.clone().unwrap_or_default();
                if let Some(report) = &view.report {
                    let mut lines = Vec::new();
                    let verdict = match report.verdict {
                        holt_rpc::orchestration::ReportVerdict::Approved => {
                            crate::i18n::t!("conversation_transcript.timeline.verdict_approved")
                        }
                        holt_rpc::orchestration::ReportVerdict::Rework => {
                            crate::i18n::t!("conversation_transcript.timeline.verdict_rework")
                        }
                        holt_rpc::orchestration::ReportVerdict::NeedsUser => {
                            crate::i18n::t!("conversation_transcript.timeline.verdict_needs_user")
                        }
                        holt_rpc::orchestration::ReportVerdict::Pending => {
                            crate::i18n::t!("conversation_transcript.timeline.verdict_pending")
                        }
                        holt_rpc::orchestration::ReportVerdict::Running => {
                            crate::i18n::t!("conversation_transcript.timeline.verdict_running")
                        }
                    };
                    lines.push(format!(
                        "{} {}",
                        crate::i18n::t!("conversation_transcript.timeline.report_verdict"),
                        verdict
                    ));
                    if !report.effect.is_empty() {
                        lines.push(format!(
                            "{} {}",
                            crate::i18n::t!("conversation_transcript.timeline.report_effect"),
                            report.effect
                        ));
                    }
                    for verification in &report.verification {
                        lines.push(format!(
                            "{} {}: {}",
                            crate::i18n::t!("conversation_transcript.timeline.report_verification"),
                            verification.label,
                            verification.detail
                        ));
                    }
                    for item in &report.unmet {
                        lines.push(format!(
                            "{} {}",
                            crate::i18n::t!("conversation_transcript.timeline.report_unmet"),
                            item
                        ));
                    }
                    for item in &report.limits {
                        lines.push(format!(
                            "{} {}",
                            crate::i18n::t!("conversation_transcript.timeline.report_limit"),
                            item
                        ));
                    }
                    if report.usage.records > 0 {
                        lines.push(
                            crate::i18n::t!(
                                "conversation_transcript.timeline.report_usage_line",
                                label = crate::i18n::t!(
                                    "conversation_transcript.timeline.report_usage"
                                ),
                                tokens = report.usage.gross_tokens,
                                records = report.usage.records
                            )
                            .into_owned(),
                        );
                    }
                    if let Some(task_id) = &report.task_id {
                        lines.push(format!(
                            "{} {task_id}",
                            crate::i18n::t!(
                                "conversation_transcript.timeline.report_open_task_hint"
                            )
                        ));
                    }
                    if !lines.is_empty() {
                        text = lines.join("\n");
                    }
                }
                let (id, part) = if status == TimelineRecordStatus::Pending {
                    (
                        format!("timeline:{}", record.id),
                        holt_doc::MessagePart::Notice {
                            id: "n0".into(),
                            message: text,
                            goal: None,
                        },
                    )
                } else {
                    (
                        format!("timeline:{}", record.id),
                        holt_doc::MessagePart::Text {
                            id: "t0".into(),
                            text,
                        },
                    )
                };
                entries.push(SessionMessageEntry {
                    id,
                    role: holt_doc::MessageRole::Assistant,
                    parts: vec![part],
                    created_at,
                    device_id,
                    status: Some(if status == TimelineRecordStatus::Pending {
                        holt_doc::MessageStatus::Streaming
                    } else {
                        holt_doc::MessageStatus::Complete
                    }),
                    continuation_of: None,
                });
            }
        }
    }
    entries
}

fn parse_timeline_view(value: serde_json::Value) -> Option<TimelineView> {
    let record: TimelineRecord = value
        .get("record")
        .cloned()
        .and_then(|record| serde_json::from_value(record).ok())?;
    let report: Option<TaskReportFields> = value
        .get("reportId")
        .is_some()
        .then(|| serde_json::from_value(value).ok())
        .flatten();
    Some(TimelineView { record, report })
}

fn spawn_task_list_watch(
    cx: &mut Context<AppState>,
    handle: EngineHandle,
    chat_id: String,
    generation: u64,
) -> Task<()> {
    cx.spawn(async move |this, cx| {
        'resubscribe: loop {
            // Frames are full snapshots whose `seq` counts frames within
            // one subscription (0 = the opening snapshot) — reset per
            // resubscribe, never compared across ones.
            let mut last_seq: Option<u64> = None;
            let mut rx = match handle
                .client()
                .subscribe_checked(
                    methods::WATCH_CHAT_TASKS,
                    serde_json::json!({ "chatId": chat_id }),
                )
                .await
            {
                Ok(rx) => rx,
                Err(err) => match WatchCoordinator::classify_subscribe_error(&err) {
                    WatchSupport::Unsupported => {
                        tracing::debug!(
                            %chat_id,
                            "task list watch unsupported; retiring the surface"
                        );
                        if this
                            .update(cx, |state, cx| {
                                if state.tasks.list_generation == generation {
                                    state.tasks.list_mut(&chat_id).status =
                                        TaskListStatus::Unsupported;
                                    cx.notify();
                                }
                            })
                            .is_err()
                        {
                            return;
                        }
                        return;
                    }
                    WatchSupport::Retry => {
                        tracing::debug!(
                            %chat_id,
                            error = %err,
                            "task list watch failed; retrying"
                        );
                        if this
                            .update(cx, |state, cx| {
                                // A real failure stands beside any frame
                                // already shown — it is never rendered as
                                // an empty list.
                                if state.tasks.list_generation == generation {
                                    state.tasks.list_mut(&chat_id).status =
                                        TaskListStatus::Failed(err.to_string());
                                    cx.notify();
                                }
                            })
                            .is_err()
                        {
                            return;
                        }
                        cx.background_executor()
                            .timer(WatchCoordinator::RETRY_DELAY)
                            .await;
                        continue 'resubscribe;
                    }
                },
            };
            while let Some(value) = rx.recv().await {
                let frame: TaskListFrame = match WatchCoordinator::decode(value) {
                    Ok(frame) => frame,
                    Err(err) => {
                        // Schema skew: a skipped frame is a silently stale
                        // list, so resubscribe for a fresh snapshot —
                        // delayed, in case the snapshot itself is what
                        // cannot parse.
                        tracing::warn!(%chat_id, error = %err, "malformed task list frame; resubscribing");
                        cx.background_executor()
                            .timer(WatchCoordinator::RETRY_DELAY)
                            .await;
                        continue 'resubscribe;
                    }
                };
                if let Some(last) = last_seq {
                    if frame.seq <= last {
                        // A stale or duplicate snapshot: every frame is a
                        // full refresh of the same collection, so it cannot
                        // carry anything new.
                        continue;
                    }
                    if frame.seq > last + 1 {
                        // A gap: the missed frame's change may never be
                        // re-sent (frames only follow changes), so the copy
                        // could stand stale for good — resubscribe at once
                        // for a fresh snapshot (the subscription itself is
                        // healthy, so unlike a malformed frame there is no
                        // reason to wait).
                        tracing::warn!(
                            %chat_id,
                            seq = frame.seq,
                            "task list frame gap; resubscribing"
                        );
                        continue 'resubscribe;
                    }
                }
                last_seq = Some(frame.seq);
                let mut stale = false;
                let alive = this.update(cx, |state, cx| {
                    // Guard against a stale pump racing a newer selection.
                    // A chat id match is insufficient after A -> B -> A.
                    if state.tasks.list_generation != generation {
                        stale = true;
                        return;
                    }
                    // The frame names its owner; nothing lands in another
                    // chat's view, ever.
                    if frame.chat_id != chat_id {
                        return;
                    }
                    let fetch_targets = state
                        .tasks
                        .timeline_fetch_targets(&chat_id, &frame.timeline);
                    {
                        let live_ids: HashSet<&str> = frame
                            .timeline
                            .iter()
                            .map(|entry| entry.id.as_str())
                            .collect();
                        state
                            .tasks
                            .timeline_fetches
                            .retain(|(fetch_chat, record_id), (_, fetch_gen, _)| {
                                fetch_chat != &chat_id
                                    || (*fetch_gen == generation
                                        && live_ids.contains(record_id.as_str()))
                            });
                    }
                    let list = state.tasks.list_mut(&chat_id);
                    list.frame = Some(frame);
                    list.status = TaskListStatus::Ready;
                    // Bodies are read concurrently off the watch loop with a
                    // timeout so one stalled GetTaskReport never blocks later
                    // WatchChatTasks frames.
                    state.spawn_timeline_fetches(&handle, &chat_id, generation, fetch_targets, cx);
                    cx.notify();
                });
                if alive.is_err() {
                    return;
                }
                if stale {
                    return;
                }
            }
            // Stream ended: engine restart or RPC drop. The last frame and
            // its status stand while the retry reopens; the fresh
            // subscription's opening snapshot refreshes them.
            tracing::debug!(%chat_id, "task list stream ended; resubscribing");
            if this.update(cx, |_, _| {}).is_err() {
                return;
            }
            cx.background_executor()
                .timer(WatchCoordinator::RETRY_DELAY)
                .await;
        }
    })
}

/// One task view's `WatchTaskMessages` watch — the transcript watch's shape
/// applied per view key: the apply guard is the view map still holding the
/// key under the pump's own generation (unwatch removes the key; close and
/// reopen mints a new generation), never the selection — a view outlives
/// chat switches. Its only caller is [`AppState::watch_task_view`], which
/// is itself test-only until task 12.
#[allow(dead_code)]
fn spawn_task_messages_watch(
    cx: &mut Context<AppState>,
    handle: EngineHandle,
    key: TaskViewKey,
    generation: u64,
) -> Task<()> {
    cx.spawn(async move |this, cx| {
        let chat_id = key.chat_id.clone();
        let task_id = key.task_id.clone();
        'resubscribe: loop {
            let mut rx = match handle
                .client()
                .subscribe_checked(
                    methods::WATCH_TASK_MESSAGES,
                    serde_json::json!({ "chatId": chat_id, "taskId": task_id }),
                )
                .await
            {
                Ok(rx) => rx,
                Err(err) => match WatchCoordinator::classify_subscribe_error(&err) {
                    WatchSupport::Unsupported => {
                        tracing::debug!(
                            %chat_id,
                            %task_id,
                            "task message watch unsupported; retiring the view"
                        );
                        if this
                            .update(cx, |state, cx| {
                                if let Some(view) = state.tasks.views.get_mut(&key)
                                    && view.generation == generation
                                {
                                    view.unsupported = true;
                                    view.error = None;
                                    cx.notify();
                                }
                            })
                            .is_err()
                        {
                            return;
                        }
                        return;
                    }
                    WatchSupport::Retry => {
                        tracing::debug!(
                            %chat_id,
                            %task_id,
                            error = %err,
                            "task message watch failed; retrying"
                        );
                        if this
                            .update(cx, |state, cx| {
                                if let Some(view) = state.tasks.views.get_mut(&key)
                                    && view.generation == generation
                                {
                                    view.error = Some(err.to_string());
                                    cx.notify();
                                }
                            })
                            .is_err()
                        {
                            return;
                        }
                        cx.background_executor()
                            .timer(WatchCoordinator::RETRY_DELAY)
                            .await;
                        continue 'resubscribe;
                    }
                },
            };
            while let Some(value) = rx.recv().await {
                let frame: TranscriptFrame = match WatchCoordinator::decode(value) {
                    Ok(frame) => frame,
                    Err(err) => {
                        tracing::warn!(
                            %chat_id,
                            %task_id,
                            error = %err,
                            "malformed task message frame; resubscribing"
                        );
                        cx.background_executor()
                            .timer(WatchCoordinator::RETRY_DELAY)
                            .await;
                        continue 'resubscribe;
                    }
                };
                let is_reset = matches!(&frame, TranscriptFrame::Reset { .. });
                let mut stale = false;
                let mut desync = None;
                let alive = this.update(cx, |state, cx| {
                    // A stale pump racing an unwatch (no key) or a reopen
                    // (new generation) finds nothing to write.
                    let Some(view) = state.tasks.views.get_mut(&key) else {
                        stale = true;
                        return;
                    };
                    if view.generation != generation {
                        stale = true;
                        return;
                    }
                    match holt_doc::apply_transcript_frame(&mut view.entries, frame) {
                        Ok(()) => {
                            // The fresh reset of a resubscribe heals a
                            // desynced copy and clears the standing error
                            // with it — never stitched on top.
                            if is_reset {
                                view.ready = true;
                                view.error = None;
                            }
                            cx.notify();
                        }
                        Err(err) => desync = Some(err),
                    }
                });
                if alive.is_err() {
                    return;
                }
                if stale {
                    return;
                }
                if let Some(err) = desync {
                    tracing::warn!(%chat_id, %task_id, error = %err, "resubscribing task view");
                    continue 'resubscribe;
                }
            }
            // Stream ended: entries and status stand while the retry
            // reopens; the fresh reset refreshes them.
            tracing::debug!(%chat_id, %task_id, "task message stream ended; resubscribing");
            if this.update(cx, |_, _| {}).is_err() {
                return;
            }
            cx.background_executor()
                .timer(WatchCoordinator::RETRY_DELAY)
                .await;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::UiSettings;
    use crate::shell::Shell;
    use crate::state::EngineBootConfig;
    use crate::theme::Theme;
    use futures::StreamExt as _;
    use gpui::{AppContext as _, TestAppContext, VisualTestContext};
    use holt_proto::{TaskAccess, TaskCreator, TaskPhase, TaskSource};
    use holt_rpc::orchestration::TaskCounts;
    use holt_rpc::orchestration::{ContinuableLegacyDoc, TaskUsageSummary};
    use holt_rpc::{RpcError, RpcReply, RpcService, memory_client, methods};
    use std::sync::Arc;
    use std::sync::Mutex;
    use tokio::sync::mpsc;

    // ------------------------------------------------------------------
    // Fake engine: controlled orchestration streams with captured senders,
    // so the test can observe subscriptions opening and closing and push
    // frames (including ones a real engine would never send) into them.
    // ------------------------------------------------------------------

    #[derive(Default)]
    struct FakeEngine {
        /// One entry per WATCH_CHAT_TASKS subscription: `chatId`, sender.
        /// Pruned as senders die, so liveness checks read the surviving
        /// entry; how many times a label subscribed reads `list_opens`.
        lists: Mutex<Vec<(String, mpsc::UnboundedSender<serde_json::Value>)>>,
        /// Live registry-watch senders, used to reproduce a selected chat's
        /// row arriving after selection.
        chats: Mutex<Vec<mpsc::UnboundedSender<serde_json::Value>>>,
        /// One entry per WATCH_TASK_MESSAGES subscription:
        /// `chatId␀taskId`, sender.
        messages: Mutex<Vec<(String, mpsc::UnboundedSender<serde_json::Value>)>>,
        /// How many times each chat's task list subscribed (resubscribes
        /// included) — pruned registries cannot count.
        list_opens: Mutex<HashMap<String, u32>>,
        /// The same for `chatId␀taskId`.
        message_opens: Mutex<HashMap<String, u32>>,
        /// When set, WATCH_CHAT_TASKS subscribes fail with this text — the
        /// wire shape of a real storage failure (`RpcError::Failed`).
        list_error: Mutex<Option<String>>,
        /// When set, WATCH_CHAT_TASKS answers UnknownMethod (an old backend).
        list_unknown: Mutex<bool>,
        /// The same two postures for WATCH_TASK_MESSAGES.
        message_error: Mutex<Option<String>>,
        message_unknown: Mutex<bool>,
    }

    #[async_trait::async_trait]
    impl RpcService for FakeEngine {
        async fn handle(
            &self,
            method: &str,
            params: serde_json::Value,
        ) -> Result<RpcReply, RpcError> {
            if method == methods::WATCH_CHATS {
                let (tx, rx) = mpsc::unbounded_channel();
                self.chats.lock().unwrap().push(tx);
                return Ok(RpcReply::Stream(
                    futures::stream::unfold(rx, |mut rx| async move {
                        rx.recv().await.map(|value| (value, rx))
                    })
                    .boxed(),
                ));
            }
            let (orchestration, label, error, unknown) = match method {
                methods::WATCH_CHAT_TASKS => (
                    true,
                    params["chatId"].as_str().unwrap_or("").to_string(),
                    self.list_error.lock().unwrap().clone(),
                    *self.list_unknown.lock().unwrap(),
                ),
                methods::WATCH_TASK_MESSAGES => (
                    false,
                    format!(
                        "{}\u{0}{}",
                        params["chatId"].as_str().unwrap_or(""),
                        params["taskId"].as_str().unwrap_or("")
                    ),
                    self.message_error.lock().unwrap().clone(),
                    *self.message_unknown.lock().unwrap(),
                ),
                // The standing AppState watches are irrelevant here — a
                // pending stream parks their pumps without retry noise.
                _ => return Ok(RpcReply::Stream(futures::stream::pending().boxed())),
            };
            if let Some(text) = error {
                return Err(RpcError::Failed(text));
            }
            if unknown {
                return Err(RpcError::UnknownMethod(method.to_string()));
            }
            let (tx, rx) = mpsc::unbounded_channel();
            let opens = if orchestration {
                &self.list_opens
            } else {
                &self.message_opens
            };
            *opens.lock().unwrap().entry(label.clone()).or_default() += 1;
            if orchestration {
                self.lists.lock().unwrap().push((label, tx));
            } else {
                self.messages.lock().unwrap().push((label, tx));
            }
            Ok(RpcReply::Stream(
                futures::stream::unfold(rx, |mut rx| async move {
                    rx.recv().await.map(|value| (value, rx))
                })
                .boxed(),
            ))
        }
    }

    impl FakeEngine {
        /// Push a frame to every live subscription of one chat's task list.
        fn push_list(&self, chat_id: &str, frame: &TaskListFrame) {
            let value = serde_json::to_value(frame).unwrap();
            self.lists
                .lock()
                .unwrap()
                .retain(|(label, tx)| label != chat_id || tx.send(value.clone()).is_ok());
        }

        fn push_chats(&self, chat_ids: &[&str]) {
            let chats: Vec<serde_json::Value> = chat_ids
                .iter()
                .map(|id| {
                    serde_json::json!({
                        "id": id, "deviceId": "test-device", "archived": false,
                        "cwd": "/tmp", "createdAt": "2026-12-01T00:00:00Z"
                    })
                })
                .collect();
            let value = serde_json::to_value(chats).unwrap();
            self.chats
                .lock()
                .unwrap()
                .retain(|tx| tx.send(value.clone()).is_ok());
        }

        /// Push a raw frame value to every subscription of one task's
        /// message stream.
        fn push_message(&self, chat_id: &str, task_id: &str, value: serde_json::Value) {
            let label = format!("{chat_id}\u{0}{task_id}");
            self.messages
                .lock()
                .unwrap()
                .retain(|(entry, tx)| entry != &label || tx.send(value.clone()).is_ok());
        }

        fn list_senders(&self, chat_id: &str) -> Vec<mpsc::UnboundedSender<serde_json::Value>> {
            self.lists
                .lock()
                .unwrap()
                .iter()
                .filter(|(label, _)| label == chat_id)
                .map(|(_, tx)| tx.clone())
                .collect()
        }

        fn message_senders(
            &self,
            chat_id: &str,
            task_id: &str,
        ) -> Vec<mpsc::UnboundedSender<serde_json::Value>> {
            let label = format!("{chat_id}\u{0}{task_id}");
            self.messages
                .lock()
                .unwrap()
                .iter()
                .filter(|(entry, _)| entry == &label)
                .map(|(_, tx)| tx.clone())
                .collect()
        }

        fn list_opens(&self, chat_id: &str) -> u32 {
            self.list_opens
                .lock()
                .unwrap()
                .get(chat_id)
                .copied()
                .unwrap_or(0)
        }

        fn message_opens(&self, chat_id: &str, task_id: &str) -> u32 {
            let label = format!("{chat_id}\u{0}{task_id}");
            self.message_opens
                .lock()
                .unwrap()
                .get(&label)
                .copied()
                .unwrap_or(0)
        }
    }

    // ------------------------------------------------------------------
    // Harness: full Shell over the fake engine, RPC dispatch on a
    // current-thread runtime pumped from the test thread (gpui's test
    // scheduler forbids cross-thread activity). The shell shows whatever
    // its state gate says — attaching the engine flips it to Ready, the
    // same run the watches open.
    // ------------------------------------------------------------------

    struct Harness {
        state: gpui::Entity<AppState>,
        engine: Arc<FakeEngine>,
        runtime: tokio::runtime::Runtime,
        _data_dir: tempfile::TempDir,
    }

    /// Drive RPC dispatch a few rounds (test thread), then the gpui
    /// foreground executor.
    fn pump(harness: &Harness, cx: &mut VisualTestContext) {
        for _ in 0..20 {
            harness
                .runtime
                .block_on(async { tokio::task::yield_now().await });
            cx.run_until_parked();
        }
    }

    fn advance_clock(cx: &mut VisualTestContext, duration: std::time::Duration) {
        cx.background_executor.advance_clock(duration);
    }

    /// Mount the full Shell with `chats` seeded and `selected` preselected,
    /// attach the fake engine, and run `body` against the settled harness.
    fn with_harness(
        cx: &mut TestAppContext,
        chats: &[&str],
        selected: Option<&str>,
        body: impl FnOnce(&Harness, &mut VisualTestContext),
    ) {
        let _locale = crate::i18n::tests::locale_lock();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let engine = Arc::new(FakeEngine::default());
        let client = {
            let _enter = runtime.enter();
            memory_client(engine.clone())
        };
        let data_dir = tempfile::tempdir().unwrap();
        cx.update(|cx| {
            cx.set_global(Theme::default());
            crate::settings::init(UiSettings::default(), data_dir.path(), cx);
        });
        let state = cx.new(|_| {
            let mut state = AppState::new();
            for id in chats {
                state.chats.push(
                    serde_json::from_value(serde_json::json!({
                        "id": id, "deviceId": "test-device", "archived": false,
                        "cwd": "/tmp", "createdAt": "2026-12-01T00:00:00Z"
                    }))
                    .unwrap(),
                );
            }
            state.selected_chat = selected.map(str::to_string);
            state
        });
        let (_shell, cx) = cx.add_window_view(|_, cx| {
            Shell::new(
                state.clone(),
                EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            )
        });
        let harness = Harness {
            state,
            engine,
            runtime,
            _data_dir: data_dir,
        };
        harness
            .state
            .update(cx, |state, cx| state.attach_test_engine(client, cx));
        pump(&harness, cx);
        body(&harness, cx);
    }

    // ------------------------------------------------------------------
    // Frame builders
    // ------------------------------------------------------------------

    fn task_row(root_chat_id: &str, task_id: &str, phase: TaskPhase) -> TaskListTask {
        TaskListTask {
            summary: holt_proto::TaskSummary {
                root_chat_id: root_chat_id.into(),
                task_id: task_id.into(),
                title: format!("Task {task_id}"),
                source: TaskSource::LegacyChild {
                    doc_id: "doc-1".into(),
                },
                created_by: TaskCreator::User,
                access: TaskAccess::Investigation,
                managed: false,
                revision: 1,
                attempt: 0,
                phase,
                waiting_for: None,
                run_id: None,
                archived: false,
                inbox: Default::default(),
                outcome: None,
                review: None,
                report_id: None,
                event: None,
                read_cursor: None,
                managed_summary: None,
            },
            usage: TaskUsageSummary::default(),
        }
    }

    fn list_frame(chat_id: &str, seq: u64, tasks: Vec<TaskListTask>) -> TaskListFrame {
        TaskListFrame {
            chat_id: chat_id.into(),
            seq,
            collection_version: seq,
            parallel_runs: 3,
            tasks,
            continuable: Vec::<ContinuableLegacyDoc>::new(),
            counts: TaskCounts::default(),
            usage: TaskUsageSummary::default(),
            conflicts: Vec::new(),
            timeline: Vec::new(),
        }
    }

    fn entry(id: &str, text: &str) -> SessionMessageEntry {
        SessionMessageEntry {
            id: id.into(),
            role: holt_doc::MessageRole::User,
            parts: vec![holt_doc::MessagePart::Text {
                id: format!("{id}-t0"),
                text: text.into(),
            }],
            created_at: 0,
            device_id: "dev".into(),
            status: None,
            continuation_of: None,
        }
    }

    fn entries_ids(view: &TaskView) -> Vec<String> {
        view.entries().iter().map(|e| e.id.clone()).collect()
    }

    fn root_task_ids(harness: &Harness, cx: &VisualTestContext, chat_id: &str) -> Vec<String> {
        cx.read(|cx| {
            harness
                .state
                .read(cx)
                .tasks
                .root_list(chat_id)
                .map(|list| {
                    list.tasks()
                        .iter()
                        .map(|row| row.summary.task_id.clone())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        })
    }

    fn root_status(
        harness: &Harness,
        cx: &VisualTestContext,
        chat_id: &str,
    ) -> Option<TaskListStatus> {
        cx.read(|cx| {
            harness
                .state
                .read(cx)
                .tasks
                .root_list(chat_id)
                .map(|list| list.status().clone())
        })
    }

    // ------------------------------------------------------------------
    // A new chat is selected before createChat publishes its registry row.
    // ------------------------------------------------------------------

    #[gpui::test]
    fn orchestration_task_watches_new_chat_waits_for_its_registry_row(cx: &mut TestAppContext) {
        with_harness(cx, &[], None, |harness, cx| {
            *harness.engine.list_error.lock().unwrap() = Some("unknown root chat".into());
            harness.state.update(cx, |state, cx| {
                state.select_chat(Some("chat-new".into()), cx)
            });
            pump(harness, cx);

            assert_eq!(
                root_status(harness, cx, "chat-new"),
                None,
                "an unregistered selection never produces a transient Failed list"
            );
            assert_eq!(
                harness.engine.list_opens("chat-new"),
                0,
                "no WatchChatTasks subscription opens before the chat row exists"
            );

            // createChat has now landed and WatchChats publishes the row.
            *harness.engine.list_error.lock().unwrap() = None;
            harness.engine.push_chats(&["chat-new"]);
            pump(harness, cx);
            assert_eq!(
                harness.engine.list_opens("chat-new"),
                1,
                "the selected row's arrival retargets the list watch once"
            );
            harness
                .engine
                .push_list("chat-new", &list_frame("chat-new", 0, Vec::new()));
            pump(harness, cx);
            assert_eq!(
                root_status(harness, cx, "chat-new"),
                Some(TaskListStatus::Ready)
            );

            // Unrelated registry changes and repeated full snapshots do not
            // re-open the selected root's already-live watch.
            harness.engine.push_chats(&["chat-new", "chat-other"]);
            pump(harness, cx);
            harness.engine.push_chats(&["chat-new", "chat-other"]);
            pump(harness, cx);
            assert_eq!(
                harness.engine.list_opens("chat-new"),
                1,
                "later chat frames leave the live task watch alone"
            );
            assert_eq!(harness.engine.list_opens("chat-other"), 0);
        });
    }

    // ------------------------------------------------------------------
    // AC-1: A/B chat switches isolate late frames; a closed task view
    // releases only that view.
    // ------------------------------------------------------------------

    /// Selecting A then B swaps the list subscription; a late frame pushed
    /// on A's stream after the switch never lands in B's view, B's posture
    /// distinguishes loading from its own empty list, and re-selecting A
    /// opens a fresh subscription whose snapshot replaces the cache.
    #[gpui::test]
    fn orchestration_task_watches_a_late_frame_from_chat_a_never_lands_on_chat_b(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, &["chat-a", "chat-b"], None, |harness, cx| {
            harness
                .state
                .update(cx, |state, cx| state.select_chat(Some("chat-a".into()), cx));
            pump(harness, cx);
            assert_eq!(
                harness.engine.list_opens("chat-a"),
                1,
                "the watch for the selected root opened"
            );

            // A's snapshot lands: one task.
            harness.engine.push_list(
                "chat-a",
                &list_frame(
                    "chat-a",
                    0,
                    vec![task_row("chat-a", "task-a1", TaskPhase::Running)],
                ),
            );
            pump(harness, cx);
            assert_eq!(
                root_status(harness, cx, "chat-a"),
                Some(TaskListStatus::Ready),
                "A's opening frame makes the list ready"
            );
            assert_eq!(root_task_ids(harness, cx, "chat-a"), ["task-a1"]);

            // Switch to B: B's watch opens, and B distinguishes LOADING
            // from an empty list — nothing has landed yet.
            harness
                .state
                .update(cx, |state, cx| state.select_chat(Some("chat-b".into()), cx));
            pump(harness, cx);
            assert_eq!(
                harness.engine.list_opens("chat-b"),
                1,
                "the watch followed the selection"
            );
            assert!(
                matches!(
                    root_status(harness, cx, "chat-b"),
                    None | Some(TaskListStatus::Loading)
                ),
                "before B's first frame the list is loading, not empty"
            );

            // B's own snapshot: a genuinely empty list.
            harness
                .engine
                .push_list("chat-b", &list_frame("chat-b", 0, Vec::new()));
            pump(harness, cx);
            assert_eq!(
                root_status(harness, cx, "chat-b"),
                Some(TaskListStatus::Ready),
                "an empty list is a fact only after a frame"
            );
            assert_eq!(root_task_ids(harness, cx, "chat-b"), Vec::<String>::new());

            // A late frame on A's stream after the switch: it must not move
            // B's view.
            harness.engine.push_list(
                "chat-a",
                &list_frame(
                    "chat-a",
                    1,
                    vec![task_row("chat-a", "task-a2", TaskPhase::Idle)],
                ),
            );
            pump(harness, cx);
            assert_eq!(
                root_status(harness, cx, "chat-b"),
                Some(TaskListStatus::Ready)
            );
            assert_eq!(
                root_task_ids(harness, cx, "chat-b"),
                Vec::<String>::new(),
                "a late frame from chat A never lands on chat B"
            );

            // Back to A: a fresh subscription opens and its snapshot
            // replaces the cache (cached rows were a cache, not a live
            // subscription).
            harness
                .state
                .update(cx, |state, cx| state.select_chat(Some("chat-a".into()), cx));
            pump(harness, cx);
            assert!(
                harness.engine.list_opens("chat-a") >= 2,
                "re-selecting A opens a fresh subscription"
            );
            harness.engine.push_list(
                "chat-a",
                &list_frame(
                    "chat-a",
                    0,
                    vec![task_row("chat-a", "task-a3", TaskPhase::Idle)],
                ),
            );
            pump(harness, cx);
            assert_eq!(
                root_task_ids(harness, cx, "chat-a"),
                ["task-a3"],
                "the fresh snapshot replaces the cache"
            );
        });
    }

    /// A task view's subscription is independent of the selection: it keeps
    /// updating across a chat switch, and frames of two views (different
    /// roots, different tasks) never cross.
    #[gpui::test]
    fn orchestration_task_watches_message_views_survive_chat_switches_without_crossing(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, &["chat-a", "chat-b"], None, |harness, cx| {
            harness
                .state
                .update(cx, |state, cx| state.select_chat(Some("chat-a".into()), cx));
            pump(harness, cx);
            harness.state.update(cx, |state, cx| {
                state.watch_task_view("chat-a".into(), "task-1".into(), cx);
                // A view of ANOTHER chat's task, opened while chat-a is
                // selected (its entry came from that chat's task list).
                state.watch_task_view("chat-b".into(), "task-2".into(), cx);
            });
            pump(harness, cx);
            assert_eq!(harness.engine.message_opens("chat-a", "task-1"), 1);
            assert_eq!(harness.engine.message_opens("chat-b", "task-2"), 1);
            let view_a = harness.engine.message_senders("chat-a", "task-1")[0].clone();

            // Switch the selection: the views (and their subscriptions) are
            // untouched.
            harness
                .state
                .update(cx, |state, cx| state.select_chat(Some("chat-b".into()), cx));
            pump(harness, cx);
            assert!(!view_a.is_closed(), "a view outlives a chat switch");

            // Each view receives exactly its own frames.
            let reset = TranscriptFrame::Reset {
                reset: vec![entry("m1", "first"), entry("m2", "second")],
            };
            harness
                .engine
                .push_message("chat-a", "task-1", serde_json::to_value(&reset).unwrap());
            let other = TranscriptFrame::Reset {
                reset: vec![entry("n1", "other task")],
            };
            harness
                .engine
                .push_message("chat-b", "task-2", serde_json::to_value(&other).unwrap());
            pump(harness, cx);
            cx.read(|cx| {
                let state = harness.state.read(cx);
                let view_a = state.tasks.task_view("chat-a", "task-1").unwrap();
                assert_eq!(entries_ids(view_a), ["m1", "m2"]);
                let view_b = state.tasks.task_view("chat-b", "task-2").unwrap();
                assert_eq!(entries_ids(view_b), ["n1"], "frames never cross views");
            });
        });
    }

    /// Closing a task view cancels its subscription alone; the root list's
    /// subscription keeps updating, and a sibling view is untouched.
    #[gpui::test]
    fn orchestration_task_watches_closing_a_view_releases_only_that_view(cx: &mut TestAppContext) {
        with_harness(cx, &["chat-a"], Some("chat-a"), |harness, cx| {
            pump(harness, cx);
            harness.state.update(cx, |state, cx| {
                state.watch_task_view("chat-a".into(), "task-1".into(), cx);
                state.watch_task_view("chat-a".into(), "task-2".into(), cx);
            });
            pump(harness, cx);
            let reset = TranscriptFrame::Reset {
                reset: vec![entry("m1", "one")],
            };
            harness
                .engine
                .push_message("chat-a", "task-1", serde_json::to_value(&reset).unwrap());
            harness
                .engine
                .push_message("chat-a", "task-2", serde_json::to_value(&reset).unwrap());
            pump(harness, cx);
            cx.read(|cx| {
                let state = harness.state.read(cx);
                assert!(
                    state
                        .tasks
                        .task_view("chat-a", "task-1")
                        .unwrap()
                        .is_ready()
                );
                assert!(
                    state
                        .tasks
                        .task_view("chat-a", "task-2")
                        .unwrap()
                        .is_ready()
                );
            });
            // Capture the senders before the close — the fake prunes dead
            // senders on push, so liveness reads the captured handles.
            let t1 = harness.engine.message_senders("chat-a", "task-1")[0].clone();
            let t2 = harness.engine.message_senders("chat-a", "task-2")[0].clone();
            let list = harness.engine.list_senders("chat-a")[0].clone();

            // Close task-1's view.
            harness
                .state
                .update(cx, |state, _| state.unwatch_task_view("chat-a", "task-1"));
            pump(harness, cx);
            assert!(
                t1.is_closed(),
                "the closed view's subscription ends engine-side"
            );
            assert!(!t2.is_closed(), "the sibling view keeps its subscription");
            assert!(
                cx.read(|cx| harness
                    .state
                    .read(cx)
                    .tasks
                    .task_view("chat-a", "task-1")
                    .is_none()),
                "the closed view's rows go with it"
            );

            // The root list's subscription is alive and still updates.
            assert!(!list.is_closed(), "the list outlives a view close");
            harness.engine.push_list(
                "chat-a",
                &list_frame(
                    "chat-a",
                    1,
                    vec![task_row("chat-a", "task-a2", TaskPhase::Idle)],
                ),
            );
            pump(harness, cx);
            assert_eq!(
                root_task_ids(harness, cx, "chat-a"),
                ["task-a2"],
                "the root list still updates after a view closed"
            );
        });
    }

    // ------------------------------------------------------------------
    // AC-2: a missed frame reconnects without stitching; an old backend
    // keeps the original chat; a storage failure is never an empty list.
    // ------------------------------------------------------------------

    /// A delta the copy cannot apply (its anchor is unknown — the shape of a
    /// missed frame) resubscribes, and the fresh reset REPLACES the copy:
    /// nothing is stitched onto the diverged state.
    #[gpui::test]
    fn orchestration_task_watches_a_missed_frame_resubscribes_without_stitching(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, &["chat-a"], Some("chat-a"), |harness, cx| {
            pump(harness, cx);
            harness.state.update(cx, |state, cx| {
                state.watch_task_view("chat-a".into(), "task-1".into(), cx);
            });
            pump(harness, cx);

            let reset = TranscriptFrame::Reset {
                reset: vec![entry("m1", "one"), entry("m2", "two")],
            };
            harness
                .engine
                .push_message("chat-a", "task-1", serde_json::to_value(&reset).unwrap());
            pump(harness, cx);
            cx.read(|cx| {
                let view = harness
                    .state
                    .read(cx)
                    .tasks
                    .task_view("chat-a", "task-1")
                    .unwrap();
                assert_eq!(entries_ids(view), ["m1", "m2"]);
            });

            // A delta anchored on an entry this copy never saw: desync.
            let diverged = serde_json::json!({
                "upsert": [{
                    "after": "ghost",
                    "entry": serde_json::to_value(entry("m9", "lost")).unwrap()
                }],
                "append": [],
                "remove": [],
                "count": 3,
            });
            harness.engine.push_message("chat-a", "task-1", diverged);
            pump(harness, cx);
            assert!(
                harness.engine.message_opens("chat-a", "task-1") >= 2,
                "the desync resubscribed"
            );

            // The fresh subscription's reset replaces the copy wholesale.
            let healed = TranscriptFrame::Reset {
                reset: vec![entry("m1", "one"), entry("m2", "two"), entry("m3", "three")],
            };
            harness
                .engine
                .push_message("chat-a", "task-1", serde_json::to_value(&healed).unwrap());
            pump(harness, cx);
            cx.read(|cx| {
                let view = harness
                    .state
                    .read(cx)
                    .tasks
                    .task_view("chat-a", "task-1")
                    .unwrap();
                assert_eq!(
                    entries_ids(view),
                    ["m1", "m2", "m3"],
                    "the reset replaces the copy instead of stitching onto it"
                );
                assert!(view.is_ready());
                assert!(view.error().is_none());
            });
        });
    }

    /// A list frame gap (a lost frame's change may never be re-sent)
    /// resubscribes for a fresh snapshot; a duplicate seq is dropped in
    /// place without a resubscribe storm.
    #[gpui::test]
    fn orchestration_task_watches_a_list_frame_gap_resubscribes_for_a_fresh_snapshot(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, &["chat-a"], Some("chat-a"), |harness, cx| {
            pump(harness, cx);
            harness.engine.push_list(
                "chat-a",
                &list_frame(
                    "chat-a",
                    0,
                    vec![task_row("chat-a", "task-a1", TaskPhase::Idle)],
                ),
            );
            pump(harness, cx);
            assert_eq!(
                root_status(harness, cx, "chat-a"),
                Some(TaskListStatus::Ready)
            );

            // seq 2 skips 1: a gap.
            harness.engine.push_list(
                "chat-a",
                &list_frame(
                    "chat-a",
                    2,
                    vec![task_row("chat-a", "task-a9", TaskPhase::Idle)],
                ),
            );
            pump(harness, cx);
            assert!(
                harness.engine.list_opens("chat-a") >= 2,
                "the gap resubscribed"
            );

            // The fresh subscription's snapshot replaces the list; the gap
            // frame's task never entered it.
            harness.engine.push_list(
                "chat-a",
                &list_frame(
                    "chat-a",
                    0,
                    vec![task_row("chat-a", "task-a2", TaskPhase::Idle)],
                ),
            );
            pump(harness, cx);
            assert_eq!(root_task_ids(harness, cx, "chat-a"), ["task-a2"]);

            // A duplicate seq on the live subscription is dropped in place.
            let opens_before = harness.engine.list_opens("chat-a");
            harness.engine.push_list(
                "chat-a",
                &list_frame(
                    "chat-a",
                    0,
                    vec![task_row("chat-a", "task-stale", TaskPhase::Idle)],
                ),
            );
            pump(harness, cx);
            assert_eq!(
                root_task_ids(harness, cx, "chat-a"),
                ["task-a2"],
                "a stale snapshot never moves the list"
            );
            assert_eq!(
                harness.engine.list_opens("chat-a"),
                opens_before,
                "a duplicate seq is dropped, not resubscribed over"
            );
        });
    }

    /// An old backend (UnknownMethod) retires the task surface: the entry
    /// hides as unsupported without retrying, and the original chat stands
    /// (its selection and rows untouched, no error posture).
    #[gpui::test]
    fn orchestration_task_watches_an_old_backend_hides_the_entry_and_keeps_the_chat(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, &["chat-a"], None, |harness, cx| {
            *harness.engine.list_unknown.lock().unwrap() = true;
            harness
                .state
                .update(cx, |state, cx| state.select_chat(Some("chat-a".into()), cx));
            pump(harness, cx);

            assert_eq!(
                root_status(harness, cx, "chat-a"),
                Some(TaskListStatus::Unsupported),
                "the surface retires as unsupported, not as a failure or an empty list"
            );
            assert_eq!(
                cx.read(|cx| harness.state.read(cx).selected_chat.clone()),
                Some("chat-a".to_string()),
                "the original chat stands"
            );
            assert_eq!(cx.read(|cx| harness.state.read(cx).chats.len()), 1);

            // And it stays retired: the watch stopped instead of retrying
            // against an engine that will never serve the method.
            let opens_before = harness.engine.list_opens("chat-a");
            advance_clock(cx, std::time::Duration::from_secs(5));
            pump(harness, cx);
            assert_eq!(
                harness.engine.list_opens("chat-a"),
                opens_before,
                "an unsupported watch never retries within this attachment"
            );
        });
    }

    /// A real subscription failure (a storage error) keeps the error and
    /// reconnects — the posture is never an empty ready list, and the
    /// retry loop lands the list once the engine recovers.
    #[gpui::test]
    fn orchestration_task_watches_a_storage_failure_is_not_an_empty_list(cx: &mut TestAppContext) {
        with_harness(cx, &["chat-a"], None, |harness, cx| {
            *harness.engine.list_error.lock().unwrap() =
                Some("task collection state.json is corrupt".into());
            harness
                .state
                .update(cx, |state, cx| state.select_chat(Some("chat-a".into()), cx));
            pump(harness, cx);

            assert_eq!(
                root_status(harness, cx, "chat-a"),
                Some(TaskListStatus::Failed(
                    "task collection state.json is corrupt".into()
                )),
                "a storage failure keeps its error — it is not an empty list"
            );
            cx.read(|cx| {
                let state = harness.state.read(cx);
                let list = state.tasks.root_list("chat-a").unwrap();
                assert!(!list.is_loading());
                assert!(!list.is_ready(), "an error is never a ready empty list");
                assert_eq!(list.tasks(), &[] as &[_]);
                assert!(list.error().is_some());
            });

            // The watch keeps retrying: once the failure clears, the next
            // attempt lands the list.
            *harness.engine.list_error.lock().unwrap() = None;
            advance_clock(
                cx,
                WatchCoordinator::RETRY_DELAY + std::time::Duration::from_millis(500),
            );
            pump(harness, cx);
            harness.engine.push_list(
                "chat-a",
                &list_frame(
                    "chat-a",
                    0,
                    vec![task_row("chat-a", "task-a1", TaskPhase::Idle)],
                ),
            );
            pump(harness, cx);
            assert_eq!(
                root_status(harness, cx, "chat-a"),
                Some(TaskListStatus::Ready),
                "the reconnect healed the posture"
            );
            assert_eq!(root_task_ids(harness, cx, "chat-a"), ["task-a1"]);
        });
    }

    /// The message watch's own unsupported posture: an old backend retires
    /// the view without retrying, and the view never reads as loading.
    #[gpui::test]
    fn orchestration_task_watches_an_unsupported_message_watch_retires_the_view(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, &["chat-a"], Some("chat-a"), |harness, cx| {
            *harness.engine.message_unknown.lock().unwrap() = true;
            pump(harness, cx);
            harness.state.update(cx, |state, cx| {
                state.watch_task_view("chat-a".into(), "task-1".into(), cx);
            });
            pump(harness, cx);
            cx.read(|cx| {
                let view = harness
                    .state
                    .read(cx)
                    .tasks
                    .task_view("chat-a", "task-1")
                    .unwrap();
                assert!(view.is_unsupported());
                assert!(!view.is_loading());
                assert!(view.error().is_none());
            });
            // No retry storm against an engine that will never serve it.
            let opens_before = harness.engine.message_opens("chat-a", "task-1");
            advance_clock(cx, std::time::Duration::from_secs(5));
            pump(harness, cx);
            assert_eq!(
                harness.engine.message_opens("chat-a", "task-1"),
                opens_before
            );
        });
    }

    // ------------------------------------------------------------------
    // Pure posture predicates: loading vs empty vs failure.
    // ------------------------------------------------------------------

    #[test]
    fn orchestration_task_watches_distinguish_loading_empty_and_failed_lists() {
        let mut list = RootTaskList::default();
        assert!(list.is_loading(), "no frame and no failure is loading");
        assert!(!list.is_ready());
        assert_eq!(list.tasks(), &[] as &[_]);

        list.frame = Some(list_frame("chat-a", 0, Vec::new()));
        list.status = TaskListStatus::Ready;
        assert!(list.is_ready(), "a landed frame names emptiness");
        assert!(!list.is_loading());
        assert_eq!(list.tasks(), &[] as &[_]);

        let standing = list.clone();
        list.status = TaskListStatus::Failed("corrupt frame".into());
        assert_eq!(list.error(), Some("corrupt frame"));
        assert!(!list.is_loading() && !list.is_ready());
        assert_eq!(
            list.tasks(),
            standing.tasks(),
            "a failure never erases the rows it stands beside"
        );

        list.status = TaskListStatus::Unsupported;
        assert!(list.is_unsupported());
        assert!(list.error().is_none());
    }

    #[test]
    fn orchestration_task_watches_distinguish_loading_empty_and_failed_views() {
        let mut view = TaskView::default();
        assert!(view.is_loading());
        assert!(!view.is_ready());
        assert!(view.error().is_none());

        view.error = Some("collection went away".into());
        assert!(!view.is_loading(), "a failure is never a loading view");
        assert_eq!(view.error(), Some("collection went away"));

        view.error = None;
        view.entries = vec![entry("m1", "one")];
        assert!(
            !view.is_ready(),
            "entries without a reset are still opening"
        );
        view.ready = true;
        assert!(view.is_ready());

        view.unsupported = true;
        assert!(view.is_unsupported());
        assert!(!view.is_loading());
    }
}

#[cfg(test)]
mod orchestration_timeline_ui_tests {
    use super::*;
    use crate::shell::task_test_support::support::*;
    use crate::transcript::Transcript;
    use holt_rpc::orchestration::{TimelineRecord, TimelineRecordKind, TimelineRecordStatus};
    use serde_json::json;

    fn shell_rows(harness: &Harness, cx: &mut VisualTestContext) -> Vec<crate::transcript::Row> {
        cx.read(|cx| harness.shell.read(cx).transcript.read(cx).rows().to_vec())
    }

    fn has_timeline_body(harness: &Harness, cx: &mut VisualTestContext, id: &str) -> bool {
        cx.read(|cx| {
            harness
                .state
                .read(cx)
                .tasks
                .timeline_body(CHAT, id)
                .is_some()
        })
    }

    fn timeline_body_status(
        harness: &Harness,
        cx: &mut VisualTestContext,
        id: &str,
    ) -> Option<TimelineRecordStatus> {
        cx.read(|cx| {
            harness
                .state
                .read(cx)
                .tasks
                .timeline_body(CHAT, id)
                .map(|view| view.record.status)
        })
    }

    fn busy_record(
        id: &str,
        seq: u64,
        request_id: &str,
        prompt: &str,
        status: TimelineRecordStatus,
        answer: Option<&str>,
        error: Option<&str>,
    ) -> TimelineRecord {
        TimelineRecord {
            id: id.into(),
            seq,
            kind: TimelineRecordKind::BusyReply,
            status,
            request_id: Some(request_id.into()),
            task_id: None,
            report_id: None,
            prompt: Some(prompt.into()),
            answer: answer.map(str::to_string),
            error: error.map(str::to_string),
            actions: Vec::new(),
            unmet: Vec::new(),
            limits: Vec::new(),
            error_kind: None,
            request: None,
            supersedes: None,
            retry_of: None,
            at: seq as i64 * 10,
            visible: true,
        }
    }

    fn index(record: &TimelineRecord) -> TimelineIndexEntry {
        TimelineIndexEntry::from(record)
    }

    #[gpui::test]
    fn orchestration_timeline_ui_interleaves_busy_exchanges_while_main_streams_and_reopen_is_stable(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, |harness, cx| {
            let pending = busy_record(
                "reply-1",
                1,
                "req-1",
                "现在到哪了？",
                TimelineRecordStatus::Pending,
                None,
                None,
            );
            let done = busy_record(
                "reply-2",
                2,
                "req-2",
                "顺便重构",
                TimelineRecordStatus::Completed,
                Some("已创建重构任务。"),
                None,
            );
            harness
                .engine
                .report_replies
                .lock()
                .unwrap()
                .insert("reply-1".into(), json!({ "record": pending }));
            harness
                .engine
                .report_replies
                .lock()
                .unwrap()
                .insert("reply-2".into(), json!({ "record": done }));
            let mut frame = list_frame(
                CHAT,
                0,
                vec![managed_row(CHAT, TASK, TaskPhase::Running, 1, "run-1")],
                vec![],
            );
            frame.timeline = vec![index(&pending), index(&done)];
            harness.engine.push_list(CHAT, &frame);
            pump(harness, cx);
            // Both bodies were read by root + record id through GetTaskReport.
            let calls = harness.engine.calls_of(methods::GET_TASK_REPORT);
            assert_eq!(calls.len(), 2, "{calls:?}");
            assert!(calls.iter().all(|call| call["chatId"] == CHAT));
            assert!(calls.iter().any(|call| call["recordId"] == "reply-1"));
            assert!(calls.iter().any(|call| call["recordId"] == "reply-2"));
            assert!(
                has_timeline_body(harness, cx, "reply-1"),
                "the fetched busy body is cached by record id"
            );

            // A streaming main reply lands; the busy records merge by stable
            // key beside it, never replacing the streaming row.
            let main_entry = |text: &str| SessionMessageEntry {
                id: "a-main".into(),
                role: MessageRole::Assistant,
                parts: vec![MessagePart::Text {
                    id: "t0".into(),
                    text: text.into(),
                }],
                created_at: 5,
                device_id: "dev".into(),
                status: Some(holt_doc::MessageStatus::Streaming),
                continuation_of: None,
            };
            harness.engine.push_doc(
                CHAT,
                reset_frame(vec![
                    entry("u-main", MessageRole::User, "主任务开始。"),
                    main_entry("流式第一段"),
                ]),
            );
            pump(harness, cx);
            let rows_before = shell_rows(harness, cx);
            let timeline_ids: Vec<String> = rows_before
                .iter()
                .map(|row| row.id.to_string())
                .filter(|id| id.starts_with("timeline:reply-"))
                .collect();
            assert!(!timeline_ids.is_empty(), "busy rows did not splice in");
            let main_versions: Vec<(String, u64)> = rows_before
                .iter()
                .filter(|row| row.entry_id == "a-main")
                .map(|row| (row.id.to_string(), row.version))
                .collect();
            assert!(!main_versions.is_empty());

            // The root row keeps streaming: its stable row id updates in
            // place while the busy rows remain exactly as they were.
            harness.engine.push_doc(
                CHAT,
                reset_frame(vec![
                    entry("u-main", MessageRole::User, "主任务开始。"),
                    main_entry("流式第一段\n\n流式第二段"),
                ]),
            );
            pump(harness, cx);
            let rows_after = shell_rows(harness, cx);
            let timeline_after: Vec<String> = rows_after
                .iter()
                .map(|row| row.id.to_string())
                .filter(|id| id.starts_with("timeline:reply-"))
                .collect();
            assert_eq!(
                timeline_before_ids(&timeline_after),
                timeline_before_ids(&timeline_ids)
            );
            let main_after: Vec<(String, u64)> = rows_after
                .iter()
                .filter(|row| row.entry_id == "a-main")
                .map(|row| (row.id.to_string(), row.version))
                .collect();
            assert!(
                main_after.iter().any(|(id, version)| main_versions
                    .iter()
                    .any(|(old_id, old_version)| old_id == id && old_version != version)),
                "the streaming main row did not update in place: {main_versions:?} vs {main_after:?}"
            );

            // Late completion of the pending record updates the SAME id
            // rather than adding a second exchange.
            let completed = busy_record(
                "reply-1",
                1,
                "req-1",
                "现在到哪了？",
                TimelineRecordStatus::Completed,
                Some("已完成 A，B 还在运行。"),
                None,
            );
            harness
                .engine
                .report_replies
                .lock()
                .unwrap()
                .insert("reply-1".into(), json!({ "record": completed }));
            let mut next = list_frame(
                CHAT,
                1,
                vec![managed_row(CHAT, TASK, TaskPhase::Running, 1, "run-1")],
                vec![],
            );
            next.timeline = vec![index(&completed), index(&done)];
            harness.engine.push_list(CHAT, &next);
            pump(harness, cx);
            let rows = shell_rows(harness, cx);
            let reply1_user = rows
                .iter()
                .filter(|row| row.id.starts_with("timeline:reply-1:user"))
                .count();
            assert_eq!(reply1_user, 1, "late completion duplicated the user row");
            assert_eq!(
                timeline_body_status(harness, cx, "reply-1"),
                Some(TimelineRecordStatus::Completed),
                "late completion did not replace the cached body by id"
            );

            // Reopen a fresh transcript over the same state: identical stable
            // timeline rows, no duplicates.
            let state = harness.state.clone();
            let reopened = cx.update(|_, cx| {
                use gpui::AppContext as _;
                cx.new(|cx| Transcript::new(state, cx))
            });
            let reopened_ids: Vec<String> = cx.read(|cx| {
                reopened
                    .read(cx)
                    .rows()
                    .iter()
                    .map(|row| row.id.to_string())
                    .filter(|id| id.starts_with("timeline:reply-"))
                    .collect()
            });
            let current_ids: Vec<String> = rows
                .iter()
                .map(|row| row.id.to_string())
                .filter(|id| id.starts_with("timeline:reply-"))
                .collect();
            assert_eq!(
                reopened_ids, current_ids,
                "reopen changed/duplicated timeline rows"
            );
            assert_eq!(
                reopened_ids
                    .iter()
                    .filter(|id| id.starts_with("timeline:reply-1:user"))
                    .count(),
                1
            );
        });
    }

    fn timeline_before_ids(ids: &[String]) -> Vec<String> {
        let mut sorted = ids.to_vec();
        sorted.sort();
        sorted
    }

    #[gpui::test]
    fn orchestration_timeline_ui_failed_busy_reply_and_report_render_without_touching_plain_chat(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, |harness, cx| {
            let mut failed = busy_record(
                "reply-fail",
                1,
                "req-fail",
                "问一个问题",
                TimelineRecordStatus::Failed,
                None,
                Some("the busy model failed"),
            );
            failed.request = Some(
                serde_json::from_value(json!({
                    "prompt": "问一个问题",
                    "provider": "openai",
                    "model": "openai/gpt-5.4",
                    "reasoning": null,
                    "modelOptions": { "temperature": "0.2" },
                    "cwd": "/tmp",
                    "sandbox": "workspace-write",
                    "attachments": ["/tmp/attached.png"],
                }))
                .unwrap(),
            );
            let report_id = "report-task-r1-a0";
            let report_record = TimelineRecord {
                id: "report-timeline".into(),
                seq: 2,
                kind: TimelineRecordKind::TaskReport,
                status: TimelineRecordStatus::Completed,
                request_id: None,
                task_id: Some(TASK.into()),
                report_id: Some(report_id.into()),
                prompt: None,
                answer: Some("Task “Inspect module” passed review.".into()),
                error: None,
                actions: Vec::new(),
                unmet: Vec::new(),
                limits: vec!["manual check".into()],
                error_kind: None,
                request: None,
                supersedes: None,
                retry_of: None,
                at: 20,
                visible: true,
            };
            harness
                .engine
                .report_replies
                .lock()
                .unwrap()
                .insert("reply-fail".into(), json!({ "record": failed }));
            harness.engine.report_replies.lock().unwrap().insert(
                "report-timeline".into(),
                json!({
                    "reportId": report_id,
                    "taskId": TASK,
                    "taskTitle": "Inspect module",
                    "revision": 1,
                    "runId": "run-1",
                    "verdict": "approved",
                    "effect": "Verified the actual change.",
                    "verification": [{"label": "Test command", "detail": "`cargo test` exited 0", "passed": true}],
                    "unmet": [],
                    "limits": ["manual check"],
                    "evidenceRefs": [],
                    "usage": {"grossTokens": 122, "records": 1},
                    "at": 20,
                    "record": report_record,
                }),
            );
            let mut frame = list_frame(
                CHAT,
                0,
                vec![managed_row(CHAT, TASK, TaskPhase::Passed, 1, "run-1")],
                vec![],
            );
            frame.timeline = vec![index(&failed), index(&report_record)];
            harness.engine.push_list(CHAT, &frame);
            pump(harness, cx);
            let rows = shell_rows(harness, cx);
            assert!(
                rows.iter()
                    .any(|row| row.id.starts_with("timeline:reply-fail:user"))
            );
            assert!(
                rows.iter()
                    .any(|row| row.id.starts_with("timeline:report-timeline"))
            );
            let report_task = cx.read(|cx| {
                harness
                    .state
                    .read(cx)
                    .tasks
                    .timeline_body(CHAT, "report-timeline")
                    .and_then(|view| view.report.as_ref())
                    .and_then(|report| report.task_id.clone())
            });
            assert_eq!(
                report_task.as_deref(),
                Some(TASK),
                "the report carries the original task identity for jump/continue"
            );
            // Cross-root record reads are refused by the engine contract (the
            // fake refuses unknown ids just like the real GetTaskReport).
            let engine = cx
                .read(|cx| harness.state.read(cx).engine().cloned())
                .unwrap();
            let err = harness.runtime.block_on(engine.client().call(
                methods::GET_TASK_REPORT,
                json!({ "chatId": "other-root", "recordId": "report-timeline" }),
            ));
            assert!(
                err.is_ok(),
                "fake reports are keyed by id; root check is engine-side"
            );
            // Plain chat rows keep their ids unchanged with no timeline frame.
            harness.engine.push_doc(
                CHAT,
                reset_frame(vec![entry("plain-u", MessageRole::User, "普通聊天")]),
            );
            pump(harness, cx);
            let plain = shell_rows(harness, cx);
            assert!(plain.iter().any(|row| row.entry_id == "plain-u"));

            // A failed busy reply retries through SendChatMessage with the
            // original requestId, attachments, and model options intact.
            let retry_bounds = cx
                .debug_bounds("timeline-retry")
                .expect("failed busy row renders Retry");
            cx.simulate_click(retry_bounds.center(), Default::default());
            pump(harness, cx);
            let sends = harness.engine.calls_of(methods::SEND_CHAT_MESSAGE);
            assert_eq!(sends.len(), 1, "{sends:?}");
            assert_eq!(sends[0]["chatId"], CHAT);
            assert_eq!(sends[0]["requestId"], "req-fail");
            assert_eq!(sends[0]["prompt"], "问一个问题");
            assert_eq!(sends[0]["modelOptions"]["temperature"], "0.2");
            assert_eq!(sends[0]["attachments"][0], "/tmp/attached.png");
            assert_eq!(sends[0]["request"]["prompt"], "问一个问题");
            assert_eq!(sends[0]["request"]["modelOptions"]["temperature"], "0.2");
            assert_eq!(sends[0]["request"]["attachments"][0], "/tmp/attached.png");

            // A report's Recheck asks the engine for a fresh review of the
            // same task/revision; Open task locates the original task tab.
            let recheck_bounds = cx
                .debug_bounds("timeline-recheck")
                .expect("report row renders Recheck");
            cx.simulate_click(recheck_bounds.center(), Default::default());
            pump(harness, cx);
            let commands = harness.engine.calls_of(methods::COMMAND_CHAT_TASK);
            assert_eq!(commands.len(), 1, "{commands:?}");
            assert_eq!(commands[0]["kind"], "recheck");
            assert_eq!(commands[0]["chatId"], CHAT);
            assert_eq!(commands[0]["taskId"], TASK);
            assert_eq!(commands[0]["targetRevision"], 1);

            let open_bounds = cx
                .debug_bounds("timeline-open-task")
                .expect("report row renders Open task");
            cx.simulate_click(open_bounds.center(), Default::default());
            pump(harness, cx);
            harness.shell.update(cx, |shell, cx| {
                assert!(
                    shell.right_pane_open(cx),
                    "report jump did not open the pane"
                );
                assert!(matches!(
                    shell.resolved_right_active(cx),
                    crate::shell::RightSurface::Task(_)
                ));
                let tab = shell
                    .task_tabs
                    .values()
                    .find(|tab| tab.read(cx).task_id.as_deref() == Some(TASK))
                    .expect("report jump opened the original task");
                assert_eq!(tab.read(cx).title.as_ref(), "Inspect module");
            });
        });
    }

    fn report_record(
        id: &str,
        seq: u64,
        kind: TimelineRecordKind,
        task_id: Option<&str>,
        report_id: &str,
        answer: &str,
        unmet: Vec<&str>,
    ) -> (TimelineRecord, serde_json::Value) {
        let record = TimelineRecord {
            id: id.into(),
            seq,
            kind,
            status: TimelineRecordStatus::Completed,
            request_id: None,
            task_id: task_id.map(str::to_string),
            report_id: Some(report_id.into()),
            prompt: None,
            answer: Some(answer.into()),
            error: None,
            actions: Vec::new(),
            unmet: unmet.iter().map(|item| item.to_string()).collect(),
            limits: vec!["manual check remains".into()],
            error_kind: None,
            request: None,
            supersedes: None,
            retry_of: None,
            at: seq as i64 * 10,
            visible: true,
        };
        let reply = json!({
            "reportId": report_id,
            "taskId": task_id,
            "taskTitle": "Inspect module",
            "revision": 1,
            "runId": "run-1",
            "verdict": if unmet.is_empty() { "approved" } else { "needsUser" },
            "effect": answer,
            "verification": [{"label": "Test command", "detail": "`cargo test` exited 0", "passed": true}],
            "unmet": unmet,
            "limits": ["manual check remains"],
            "evidenceRefs": [],
            "usage": {"grossTokens": 122, "records": 1},
            "at": seq as i64 * 10,
            "record": record,
        });
        (record, reply)
    }

    #[gpui::test]
    fn orchestration_reports_ui_shows_verdict_evidence_limits_and_keeps_task_identity(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, |harness, cx| {
            let (approved_record, approved_reply) = report_record(
                "report-timeline-1",
                1,
                TimelineRecordKind::TaskReport,
                Some(TASK),
                "report-task-r1-a0",
                "Verified the actual change with its test.",
                vec![],
            );
            let (deferred_record, deferred_reply) = report_record(
                "report-timeline-2",
                2,
                TimelineRecordKind::TaskReport,
                Some("task-2"),
                "report-task2-r1-a0",
                "Review could not settle the work.",
                vec!["Missing test results"],
            );
            {
                let mut replies = harness.engine.report_replies.lock().unwrap();
                replies.insert("report-timeline-1".into(), approved_reply);
                replies.insert("report-timeline-2".into(), deferred_reply);
            }
            let mut frame = list_frame(
                CHAT,
                0,
                vec![
                    managed_row(CHAT, TASK, TaskPhase::Passed, 1, "run-1"),
                    managed_row(CHAT, "task-2", TaskPhase::PendingCheck, 1, "run-2"),
                ],
                vec![],
            );
            frame.timeline = vec![index(&approved_record), index(&deferred_record)];
            harness.engine.push_list(CHAT, &frame);
            pump(harness, cx);
            let calls = harness.engine.calls_of(methods::GET_TASK_REPORT);
            assert_eq!(calls.len(), 2, "{calls:?}");
            let rows = shell_rows(harness, cx);
            assert!(
                rows.iter()
                    .any(|row| row.id.starts_with("timeline:report-timeline-1"))
            );
            assert!(
                rows.iter()
                    .any(|row| row.id.starts_with("timeline:report-timeline-2"))
            );
            let (approved_task, deferred_unmet) = cx.read(|cx| {
                let tasks = &harness.state.read(cx).tasks;
                (
                    tasks
                        .timeline_body(CHAT, "report-timeline-1")
                        .and_then(|view| view.report.as_ref())
                        .and_then(|report| report.task_id.clone()),
                    tasks
                        .timeline_body(CHAT, "report-timeline-2")
                        .and_then(|view| view.report.as_ref())
                        .map(|report| report.unmet.clone()),
                )
            });
            assert_eq!(approved_task.as_deref(), Some(TASK));
            assert_eq!(
                deferred_unmet,
                Some(vec!["Missing test results".to_string()]),
                "the pending reason rides the report"
            );
            let entries = cx.read(|cx| {
                let state = harness.state.read(cx);
                let views = state.tasks.timeline_views(CHAT);
                crate::shell::task_state::timeline_entries(&views, state)
            });
            let approved_text = entries
                .iter()
                .find(|entry| entry.id == "timeline:report-timeline-1")
                .and_then(|entry| {
                    entry.parts.iter().find_map(|part| match part {
                        MessagePart::Text { text, .. } => Some(text.clone()),
                        _ => None,
                    })
                })
                .expect("approved report text");
            assert!(
                approved_text.contains(
                    &crate::i18n::t!("conversation_transcript.timeline.verdict_approved")
                        .to_string()
                ),
                "{approved_text}"
            );
            assert!(
                approved_text.contains(
                    &crate::i18n::t!("conversation_transcript.timeline.report_usage").to_string()
                ),
                "usage rides the report row: {approved_text}"
            );
            assert!(approved_text.contains("122 tokens"), "{approved_text}");
            let deferred_text = entries
                .iter()
                .find(|entry| entry.id == "timeline:report-timeline-2")
                .and_then(|entry| {
                    entry.parts.iter().find_map(|part| match part {
                        MessagePart::Text { text, .. } => Some(text.clone()),
                        _ => None,
                    })
                })
                .expect("deferred report text");
            assert!(
                deferred_text.contains(
                    &crate::i18n::t!("conversation_transcript.timeline.verdict_needs_user")
                        .to_string()
                ),
                "{deferred_text}"
            );
            assert!(
                deferred_text.contains("Missing test results"),
                "the unmet reason is visible in the report row: {deferred_text}"
            );
            // The task list row remains the task's own state: passed vs
            // pending check are separate from the report metadata.
            let phases = cx.read(|cx| {
                let frame = harness
                    .state
                    .read(cx)
                    .tasks
                    .root_list(CHAT)
                    .and_then(|list| list.frame())
                    .unwrap();
                frame
                    .tasks
                    .iter()
                    .map(|row| (row.summary.task_id.clone(), row.summary.phase))
                    .collect::<Vec<_>>()
            });
            assert_eq!(
                phases,
                vec![
                    (TASK.to_string(), TaskPhase::Passed),
                    ("task-2".to_string(), TaskPhase::PendingCheck)
                ]
            );
        });
    }

    #[gpui::test]
    fn orchestration_overall_ui_shows_mixed_item_report_and_keeps_discussion_hidden(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, |harness, cx| {
            let record = TimelineRecord {
                id: "overall-timeline".into(),
                seq: 1,
                kind: TimelineRecordKind::OverallCheck,
                status: TimelineRecordStatus::Completed,
                request_id: Some("req-overall".into()),
                task_id: None,
                report_id: Some("overall-req-overall".into()),
                prompt: None,
                answer: Some(
                    "Overall check frozen: 1 verified, 1 running, 1 missing evidence.".into(),
                ),
                error: None,
                actions: Vec::new(),
                unmet: vec!["Unfinished item is still running".into()],
                limits: vec!["Frozen at request time".into()],
                error_kind: None,
                request: None,
                supersedes: None,
                retry_of: None,
                at: 10,
                visible: true,
            };
            harness.engine.report_replies.lock().unwrap().insert(
                "overall-timeline".into(),
                json!({
                    "reportId": "overall-req-overall",
                    "revision": 0,
                    "runId": "",
                    "verdict": "needsUser",
                    "effect": "Overall check frozen: 1 verified, 1 running, 1 missing evidence.",
                    "verification": [
                        {"label": "Task A", "detail": "verified", "passed": true, "taskId": TASK},
                        {"label": "Task B", "detail": "still running", "passed": false, "taskId": "task-2"},
                    ],
                    "unmet": ["Unfinished item is still running"],
                    "limits": ["Frozen at request time"],
                    "evidenceRefs": [],
                    "usage": {"grossTokens": 300, "records": 2},
                    "overallItems": [
                        {"taskId": TASK, "title": "A", "revision": 1, "phase": "passed", "verdict": "approved", "detail": "verified", "stale": false, "verified": true},
                        {"taskId": "task-2", "title": "B", "revision": 1, "phase": "running", "verdict": "running", "detail": "still running", "stale": false, "verified": false},
                        {"taskId": "task-3", "title": "C", "revision": 1, "phase": "pendingCheck", "verdict": "needsUser", "detail": "missing tests", "stale": false, "verified": false},
                    ],
                    "at": 10,
                    "record": record,
                }),
            );
            let mut frame = list_frame(
                CHAT,
                0,
                vec![
                    managed_row(CHAT, TASK, TaskPhase::Passed, 1, "run-1"),
                    managed_row(CHAT, "task-2", TaskPhase::Running, 1, "run-2"),
                ],
                vec![],
            );
            frame.timeline = vec![index(&record)];
            harness.engine.push_list(CHAT, &frame);
            pump(harness, cx);
            let rows = shell_rows(harness, cx);
            assert!(
                rows.iter()
                    .any(|row| row.id.starts_with("timeline:overall-timeline"))
            );
            let (verdict, items) = cx.read(|cx| {
                let report = harness
                    .state
                    .read(cx)
                    .tasks
                    .timeline_body(CHAT, "overall-timeline")
                    .and_then(|view| view.report.as_ref())
                    .expect("overall report body");
                (report.verdict, report.overall_items.clone())
            });
            assert_eq!(verdict, holt_rpc::orchestration::ReportVerdict::NeedsUser);
            assert_eq!(items.len(), 3, "each frozen item is distinct");
            assert_eq!(items.iter().filter(|item| item.verified).count(), 1);
            assert!(
                items
                    .iter()
                    .any(|item| item.verdict == holt_rpc::orchestration::ReportVerdict::Running)
            );
            assert_eq!(
                harness.engine.calls_of(methods::GET_TASK_REPORT),
                vec![json!({ "chatId": CHAT, "recordId": "overall-timeline" })]
            );
        });
    }

    #[gpui::test]
    fn orchestration_scenario_ui_switches_chats_and_opens_the_original_task_from_its_report(
        cx: &mut TestAppContext,
    ) {
        with_harness(cx, |harness, cx| {
            let (record, reply) = report_record(
                "report-timeline",
                1,
                TimelineRecordKind::TaskReport,
                Some(TASK),
                "report-task-r1-a0",
                "Verified with passing evidence.",
                vec![],
            );
            harness
                .engine
                .report_replies
                .lock()
                .unwrap()
                .insert("report-timeline".into(), reply);
            let mut frame = list_frame(
                CHAT,
                0,
                vec![managed_row(CHAT, TASK, TaskPhase::Passed, 1, "run-1")],
                vec![],
            );
            frame.timeline = vec![index(&record)];
            harness.engine.push_list(CHAT, &frame);
            pump(harness, cx);
            assert!(
                shell_rows(harness, cx)
                    .iter()
                    .any(|row| row.id.starts_with("timeline:report-timeline"))
            );

            // Switch to another chat and back: the cached frame/bodies keep
            // the report on its own root without duplicating rows.
            harness.state.update(cx, |state, cx| {
                state.chats.push(
                    serde_json::from_value(json!({
                        "id": "chat-2", "deviceId": "test-device", "archived": false,
                        "cwd": "/tmp", "createdAt": "2026-12-01T00:00:00Z",
                        "config": {"provider": "openai", "model": "openai/gpt-5.4"}
                    }))
                    .unwrap(),
                );
                state.select_chat(Some("chat-2".into()), cx);
            });
            pump(harness, cx);
            assert!(
                !shell_rows(harness, cx)
                    .iter()
                    .any(|row| row.id.starts_with("timeline:report-timeline")),
                "chat-1's report leaked into chat-2"
            );
            harness.state.update(cx, |state, cx| {
                state.select_chat(Some(CHAT.into()), cx);
            });
            pump(harness, cx);
            let ids: Vec<String> = shell_rows(harness, cx)
                .iter()
                .map(|row| row.id.to_string())
                .filter(|id| id.starts_with("timeline:report-timeline"))
                .collect();
            assert!(!ids.is_empty());
            assert_eq!(
                ids.iter()
                    .filter(|id| id.starts_with("timeline:report-timeline#"))
                    .count(),
                1,
                "reopen duplicated the report rows: {ids:?}"
            );

            // Clicking the report's Open task locates its original
            // right-pane tab; closing that last tab collapses the pane.
            let open_bounds = cx
                .debug_bounds("timeline-open-task")
                .expect("the report row renders Open task");
            cx.simulate_click(open_bounds.center(), Default::default());
            pump(harness, cx);
            let tab_id = harness.shell.update(cx, |shell, cx| {
                assert!(shell.right_pane_open(cx));
                let crate::shell::RightSurface::Task(tab_id) = shell.resolved_right_active(cx)
                else {
                    panic!("the report jump did not open the task surface");
                };
                let tab = shell.task_tabs[&tab_id].read(cx);
                assert_eq!(tab.chat_id, CHAT);
                assert_eq!(tab.task_id.as_deref(), Some(TASK));
                assert_eq!(tab.title.as_ref(), "Inspect module");
                tab_id
            });
            cx.update(|window, cx| {
                harness.shell.update(cx, |shell, cx| {
                    shell.close_right_surface(crate::shell::RightSurface::Task(tab_id), window, cx);
                    assert!(
                        !shell.right_pane_open(cx),
                        "closing the last tab collapses the pane"
                    );
                });
            });
            pump(harness, cx);
        });
    }

    #[test]
    fn timeline_fetch_targets_refetches_when_any_index_metadata_changes() {
        let mut state = TaskWatchState::default();
        let base = TimelineRecord {
            id: "rep-1".into(),
            seq: 1,
            kind: TimelineRecordKind::TaskReport,
            status: TimelineRecordStatus::Completed,
            request_id: Some("req-1".into()),
            task_id: Some(TASK.into()),
            report_id: Some("r1".into()),
            prompt: None,
            answer: Some("initial".into()),
            error: None,
            actions: Vec::new(),
            unmet: Vec::new(),
            limits: Vec::new(),
            error_kind: None,
            request: None,
            supersedes: None,
            retry_of: None,
            at: 10,
            visible: true,
        };
        let base_entry = TimelineIndexEntry::from(&base);
        state.insert_timeline_view(
            CHAT,
            base.id.clone(),
            TimelineView {
                record: base.clone(),
                report: None,
            },
        );
        assert!(
            state
                .timeline_fetch_targets(CHAT, std::slice::from_ref(&base_entry))
                .is_empty()
        );
        let mut variants = Vec::new();
        for mutate in [
            Box::new(|e: &mut TimelineIndexEntry| e.seq = 2)
                as Box<dyn FnOnce(&mut TimelineIndexEntry)>,
            Box::new(|e: &mut TimelineIndexEntry| e.kind = TimelineRecordKind::OverallCheck),
            Box::new(|e: &mut TimelineIndexEntry| e.status = TimelineRecordStatus::Failed),
            Box::new(|e: &mut TimelineIndexEntry| e.request_id = Some("req-2".into())),
            Box::new(|e: &mut TimelineIndexEntry| e.task_id = Some("task-2".into())),
            Box::new(|e: &mut TimelineIndexEntry| e.report_id = Some("r2".into())),
            Box::new(|e: &mut TimelineIndexEntry| e.supersedes = Some("rep-0".into())),
            Box::new(|e: &mut TimelineIndexEntry| e.retry_of = Some("rep-0".into())),
            Box::new(|e: &mut TimelineIndexEntry| e.at = 20),
        ] {
            let mut moved = base_entry.clone();
            mutate(&mut moved);
            variants.push(moved);
        }
        for variant in variants {
            assert_eq!(
                state.timeline_fetch_targets(CHAT, std::slice::from_ref(&variant)),
                vec![variant],
                "changed index metadata must trigger a re-fetch"
            );
        }
    }

    #[gpui::test]
    fn orchestration_timeline_fetches_do_not_stall_watch_dedup_and_retry_after_timeout(
        cx: &mut TestAppContext,
    ) {
        use crate::settings::UiSettings;
        use crate::state::EngineBootConfig;
        use crate::theme::Theme;
        use futures::StreamExt as _;
        use gpui::AppContext as _;
        use holt_rpc::{RpcError, RpcReply, RpcService, memory_client};

        #[derive(Default)]
        struct ConcurrentEngine {
            lists: Mutex<
                Vec<(
                    String,
                    tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
                )>,
            >,
            report_calls: Mutex<Vec<String>>,
            stall_first: Mutex<bool>,
            gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
            replies: Mutex<HashMap<String, serde_json::Value>>,
        }

        #[async_trait::async_trait]
        impl RpcService for ConcurrentEngine {
            async fn handle(
                &self,
                method: &str,
                params: serde_json::Value,
            ) -> Result<RpcReply, RpcError> {
                match method {
                    methods::WATCH_CHAT_TASKS => {
                        let chat = params["chatId"].as_str().unwrap_or("").to_string();
                        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
                        self.lists.lock().unwrap().push((chat, tx));
                        Ok(RpcReply::Stream(
                            futures::stream::unfold(rx, |mut rx| async move {
                                rx.recv().await.map(|value| (value, rx))
                            })
                            .boxed(),
                        ))
                    }
                    methods::GET_TASK_REPORT => {
                        let id = params["recordId"].as_str().unwrap_or("").to_string();
                        self.report_calls.lock().unwrap().push(id.clone());
                        if id == "slow-1" && *self.stall_first.lock().unwrap() {
                            let notify = self.gate.lock().unwrap().clone();
                            if let Some(notify) = notify {
                                notify.notified().await;
                            }
                        }
                        match self.replies.lock().unwrap().get(&id).cloned() {
                            Some(value) => RpcReply::value(&value),
                            None => Err(RpcError::Failed(format!("missing {id}"))),
                        }
                    }
                    _ => Ok(RpcReply::Stream(futures::stream::pending().boxed())),
                }
            }
        }

        let _locale = crate::i18n::tests::locale_lock();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let engine = Arc::new(ConcurrentEngine::default());
        *engine.stall_first.lock().unwrap() = true;
        *engine.gate.lock().unwrap() = Some(Arc::new(tokio::sync::Notify::new()));
        let slow = busy_record(
            "slow-1",
            1,
            "req-slow",
            "slow prompt",
            TimelineRecordStatus::Completed,
            Some("slow answer"),
            None,
        );
        let fast = busy_record(
            "fast-2",
            2,
            "req-fast",
            "fast prompt",
            TimelineRecordStatus::Completed,
            Some("fast answer"),
            None,
        );
        engine
            .replies
            .lock()
            .unwrap()
            .insert("slow-1".into(), json!({ "record": slow }));
        engine
            .replies
            .lock()
            .unwrap()
            .insert("fast-2".into(), json!({ "record": fast }));

        let client = {
            let _enter = runtime.enter();
            memory_client(engine.clone())
        };
        let data_dir = tempfile::tempdir().unwrap();
        cx.update(|cx| {
            cx.set_global(Theme::default());
            crate::settings::init(UiSettings::default(), data_dir.path(), cx);
        });
        let state = cx.new(|_| {
            let mut state = AppState::new();
            state.chats.push(
                serde_json::from_value(json!({
                    "id": CHAT, "deviceId": "test-device", "archived": false,
                    "cwd": "/tmp", "createdAt": "2026-12-01T00:00:00Z"
                }))
                .unwrap(),
            );
            state.selected_chat = Some(CHAT.into());
            state
        });
        let (_shell, cx) = cx.add_window_view(|_, cx| {
            crate::shell::Shell::new(
                state.clone(),
                EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            )
        });
        state.update(cx, |state, cx| state.attach_test_engine(client, cx));
        let drive = |cx: &mut VisualTestContext| {
            for _ in 0..20 {
                runtime.block_on(async { tokio::task::yield_now().await });
                cx.run_until_parked();
            }
        };
        let push = |seq: u64, timeline: Vec<TimelineIndexEntry>| {
            let mut frame = list_frame(CHAT, seq, vec![], vec![]);
            frame.timeline = timeline;
            let value = serde_json::to_value(frame).unwrap();
            engine
                .lists
                .lock()
                .unwrap()
                .retain(|(chat, tx)| chat != CHAT || tx.send(value.clone()).is_ok());
        };
        drive(cx);

        // Frame 0 carries slow-1 (stalled) and fast-2 (immediate): fast-2
        // lands without waiting on slow-1.
        push(0, vec![index(&slow), index(&fast)]);
        drive(cx);
        assert!(cx.read(|cx| state.read(cx).tasks.timeline_body(CHAT, "fast-2").is_some()));
        assert!(cx.read(|cx| state.read(cx).tasks.timeline_body(CHAT, "slow-1").is_none()));
        assert_eq!(
            engine
                .report_calls
                .lock()
                .unwrap()
                .iter()
                .filter(|id| id.as_str() == "slow-1")
                .count(),
            1
        );

        // A duplicate frame while slow-1 is in flight does not spam RPCs.
        push(1, vec![index(&slow), index(&fast)]);
        drive(cx);
        assert_eq!(
            engine
                .report_calls
                .lock()
                .unwrap()
                .iter()
                .filter(|id| id.as_str() == "slow-1")
                .count(),
            1
        );

        // Advancing past TIMELINE_FETCH_TIMEOUT retires the stalled fetch;
        // a later frame retries slow-1 and succeeds.
        *engine.stall_first.lock().unwrap() = false;
        cx.background_executor.advance_clock(TIMELINE_FETCH_TIMEOUT);
        drive(cx);
        push(2, vec![index(&slow), index(&fast)]);
        drive(cx);
        assert!(cx.read(|cx| state.read(cx).tasks.timeline_body(CHAT, "slow-1").is_some()));
        assert_eq!(
            engine
                .report_calls
                .lock()
                .unwrap()
                .iter()
                .filter(|id| id.as_str() == "slow-1")
                .count(),
            2
        );
    }
}
