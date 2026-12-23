//! App state: the engine connection, entity lists, and the selected chat's
//! transcript — one gpui [`Entity`] the whole shell renders from.
//!
//! ## EngineHandle
//! The UI talks to the backend over the typed RPC. [`EngineHandle::bootstrap`]
//! embeds the backend (the local `holt-engine` backend) in-process over the
//! in-memory RPC transport ([`InProcessEngine`]). The backend remains behind the same RPC contract.
//!
//! ## Async bridging
//! `bootstrap` runs on tokio via [`crate::tokio_bridge::Tokio::spawn`]. Once an
//! [`RpcClient`] exists, its `call`/`subscribe` futures are runtime-agnostic (tokio channels),
//! so subscription pumps run on gpui's own executor via `cx.spawn` and fold each
//! frame into the entity with `this.update(...)` + `cx.notify()`.
//!
//! Pure logic (sort order, staleness, gate phase) lives in free functions with
//! unit tests; rendering reads them.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use gpui::{App, Context, Entity, Task};
use serde::de::DeserializeOwned;

use crate::comments::DiffComment;
use crate::tokio_bridge::Tokio;
use holt_doc::{SessionMessageEntry, TranscriptDesync, TranscriptFrame};
use holt_engine::{EngineConfig, LocalEngine};
use holt_proto::{
    AuthState, ChangeRequestSummary, Chat, ChatIndicator, CheckoutChangeRequestStatus, EngineInfo,
    HOME_SPACE_ID, Session, Space, WorkspaceScope,
};
use holt_rpc::retries::TurnRetryNotice;
use holt_rpc::{RpcClient, RpcError, memory_client, methods};

use crate::change_requests::{
    ChangeRequestClientState, ChangeRequestWatchKey, desired_watch_targets, watch_params,
};
use crate::shell::task_state::TaskWatchState;
use crate::watch_coordinator::WatchCoordinator;

// ---------------------------------------------------------------------------
// Engine handle
// ---------------------------------------------------------------------------

/// Everything needed to reach (or start) an engine.
#[derive(Debug, Clone)]
pub struct EngineBootConfig {
    /// Data directory for the embedded engine (`~/.holt`).
    pub data_dir: PathBuf,
}

/// How this UI reached its engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineMode {
    /// Engine embedded in this process (in-memory RPC transport).
    InProcess,
}

/// Owns the backend connection. Ends at an [`RpcClient`] speaking the typed
/// RPC; the trait exists so teardown stays backend-owned.
#[async_trait]
trait EngineBackend: Send + Sync {
    fn client(&self) -> &RpcClient;
    fn mode(&self) -> EngineMode;
    /// Graceful teardown (drains runs / flushes state for the backend).
    async fn shutdown(&self);
}

/// Embedded backend: owns the [`LocalEngine`] and an in-memory RPC loop.
struct InProcessEngine {
    _engine: Arc<LocalEngine>,
    client: RpcClient,
}

#[async_trait]
impl EngineBackend for InProcessEngine {
    fn client(&self) -> &RpcClient {
        &self.client
    }
    fn mode(&self) -> EngineMode {
        EngineMode::InProcess
    }
    async fn shutdown(&self) {
        let engine = self._engine.clone();
        let _ = tokio::task::spawn_blocking(move || engine.shutdown()).await;
    }
}

/// Cheaply clonable handle to the backend.
#[derive(Clone)]
pub struct EngineHandle {
    inner: Arc<dyn EngineBackend>,
    engine_info: EngineInfo,
}

impl EngineHandle {
    /// Assemble the backend in-process and connect over the memory transport.
    /// Must run on the tokio runtime (`Tokio::spawn`): the transport spawns
    /// tokio tasks.
    pub async fn bootstrap(config: EngineBootConfig) -> anyhow::Result<EngineHandle> {
        let engine = Arc::new(LocalEngine::assemble(&EngineConfig {
            data_dir: config.data_dir,
            personal_skills_dir: None,
            stream_fn: None,
            search_backend_resolver: None,
            clock: None,
            exec_shell: None,
        })?);
        let engine_info = engine.engine_info().clone();
        let client = memory_client(engine.clone());
        Ok(EngineHandle {
            inner: Arc::new(InProcessEngine {
                _engine: engine,
                client,
            }),
            engine_info,
        })
    }

    pub fn client(&self) -> &RpcClient {
        self.inner.client()
    }

    pub fn mode(&self) -> EngineMode {
        self.inner.mode()
    }

    pub fn engine_info(&self) -> &EngineInfo {
        &self.engine_info
    }

    pub async fn shutdown(&self) {
        self.inner.shutdown().await;
    }
}

// ---------------------------------------------------------------------------
// Pure state + reducers
// ---------------------------------------------------------------------------

// The frontend-agnostic derivations (sort orders, staleness gating, sidebar
// grouping, the boot gate, relative times) live in `holt_proto::view`, pure
// and with their own test suite. Re-exported here because every call site in
// this crate reads them as `state::…`.
pub use holt_proto::view::{
    ChatGroup, ConnectionStatus, GatePhase, Indicator, SESSION_STALE_MS, attention_rank,
    chat_location, display_status, effective_indicator, format_time_ago, gate_phase, group_chats,
    parse_auth_state, project_label, sort_active, sort_chats, sort_spaces, sort_tabs,
};

// ---------------------------------------------------------------------------
// AppState entity
// ---------------------------------------------------------------------------

/// A composer send whose doc command is queued but not yet executed by the
/// chat's host device — cleared when the host writes the user message back
/// into the transcript (same client-minted id as the [`AppState::echoes`]
/// dedup); past [`UNDELIVERED_GRACE_MS`] it surfaces as the explicit
/// failed/retry state instead.
#[derive(Debug, Clone)]
struct PendingSend {
    message_id: String,
    started: DateTime<Utc>,
}

/// How long an unadopted send reads as Working/Sending (or Queued when the
/// path is degraded) before flipping to the EXPLICIT failed state with a
/// retry affordance. The old 30s overlay silently expired back to Idle with
/// no visible trace of the send at all — the exact hole the 2026-08-19
/// incident fell into.
pub const UNDELIVERED_GRACE_MS: i64 = 120_000;

/// A send's attachment-upload leg in flight. `done` is bumped by the upload
/// task per completed chunk (binary bytes); the working label reads it every
/// paint (the spinner already animates each frame), so no notify plumbing is
/// needed. A slow upload renders as "Uploading… N%" instead of a
/// hang-indistinguishable "Sending…" (2026-08-18 user report).
pub struct UploadProgress {
    done: std::sync::Arc<std::sync::atomic::AtomicU64>,
    total: u64,
}

/// The owner of a workspace path search (`SearchFiles`): the selected Chat
/// (its working directory), or a Space before a Chat exists. Exactly one —
/// the type encodes what two `Option<String>`s would only imply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchSelector {
    Chat(String),
    Space(String),
}

impl SearchSelector {
    /// The `(chatId, spaceId)` pair the RPC's params carry.
    pub fn ids(&self) -> (Option<&str>, Option<&str>) {
        match self {
            SearchSelector::Chat(id) => (Some(id), None),
            SearchSelector::Space(id) => (None, Some(id)),
        }
    }
}

/// Where a whole-Turn restore from the change card stands. Session-only: a
/// restart forgets it, and a repeat restore answers "already restored".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnRestoreMark {
    Running,
    Restored,
    /// Some files were refused (changed since, later Turn, …).
    Partial,
    Failed,
}

/// Root application state. Reducer methods (`apply_*`, [`Self::session_for`], …)
/// are plain `&mut self` functions so tests construct the struct directly; gpui
/// glue ([`Self::bootstrap`], [`Self::select_chat`]) layers subscriptions on top.
pub struct AppState {
    pub connection: ConnectionStatus,
    /// Fixed data boundary of the attached engine. Authentication may change
    /// in place, but changing this scope requires assembling a new runtime.
    pub workspace_scope: Option<WorkspaceScope>,
    /// Auth stream value; `None` until the engine reports one (M4).
    pub auth: Option<AuthState>,
    /// Live edge posture (WatchConnectivity): drives the connection pill,
    /// composer honesty ("will queue"), and the Queued send badges.
    pub connectivity: holt_proto::Connectivity,
    /// App self-update posture (UpdateStatus): drives the sidebar's update
    /// button.
    pub update: holt_proto::UpdateStatus,
    /// Sorted (see [`sort_spaces`]).
    pub spaces: Vec<Space>,
    /// Sorted (see [`sort_chats`]); includes archived rows — views filter.
    pub chats: Vec<Chat>,
    pub sessions: Vec<Session>,
    /// Routines with their next fire (WatchRoutines), in creation order.
    pub routines: Vec<holt_proto::RoutineView>,
    /// The engine's background processes (WatchBackgroundProcesses), all
    /// chats — Chat Controls' Background section filters by the selected
    /// chat.
    pub background_processes: Vec<holt_rpc::background::BackgroundProcessStatus>,
    /// The project the new-session canvas mints into. Healed by
    /// [`Self::apply_spaces`] when the row vanishes; selecting a chat implies
    /// its project.
    pub selected_space: Option<String>,
    pub selected_chat: Option<String>,
    /// Boot auto-select happened (or a manual selection superseded it).
    pub auto_selected: bool,
    /// First chats / spaces watch frame has landed — device-local state that
    /// prunes against the doc (open tabs, the sidebar space filter) must not
    /// judge by the empty pre-sync lists.
    pub chats_synced: bool,
    pub spaces_synced: bool,
    pending_deep_link: Option<crate::links::ChatLink>,
    deep_link_notice: Option<String>,
    /// Joined transcript of the selected chat (continuations folded engine-side).
    pub transcript: Vec<SessionMessageEntry>,
    /// The selected chat's opening `WatchDocMessages` reset has landed. An
    /// empty transcript is otherwise indistinguishable from the pre-replay
    /// gap after selection, where optimistic echoes may already be visible.
    pub transcript_replayed: bool,
    /// Live provider-retry notice (WatchTurnRetry): the selected chat's
    /// live Turn is backing off a transient provider failure before its
    /// next attempt. Transient UI state only — never persisted, cleared as
    /// soon as transcript frames resume (the retry is producing again or
    /// the Turn settled). Rendered as a chip under the streaming entry.
    pub turn_retry: Option<TurnRetryNotice>,
    /// Identifies the active primary transcript subscription. The selected
    /// chat id alone cannot distinguish an old A watcher from a new A watcher
    /// after an A -> B -> A switch.
    transcript_watch_generation: u64,
    pub message_queue: Option<holt_proto::MessageQueue>,
    message_queue_task: Option<Task<()>>,
    pub(crate) chat_usage: Option<holt_proto::ChatUsage>,
    chat_usage_task: Option<Task<()>>,
    /// The chat a `PreviewChatContext` request is currently in flight for.
    /// One at a time: the report tab and the usage popover can both ask, and
    /// each preview build mounts MCP — duplicates are cost, not freshness.
    /// Cleared when the frame's snapshot lands (or the reply fails), and on
    /// every chat switch.
    pub(crate) context_preview_pending: Option<String>,
    /// The selected chat's Turn change sets (ADR-turn-change-sets-and-review), keyed by each Turn's
    /// user-message id: the live current Turn's moving set from
    /// `WatchTurnChangeSet`, its frozen final at settle, and history restored
    /// by id after a restart. Empty sets never enter — an empty card is not a
    /// result.
    pub turn_change_sets: HashMap<String, holt_proto::TurnChangeSet>,
    /// Whole-Turn restores started from the card, keyed like the sets.
    pub turn_restores: HashMap<String, TurnRestoreMark>,
    turn_change_set_task: Option<Task<()>>,
    /// Optimistic user echoes per chat id, shown until the doc frame carrying
    /// the same message id arrives (client-minted ids make dedup exact).
    echoes: HashMap<String, Vec<SessionMessageEntry>>,
    /// Send-in-flight overlay per chat id: a queued doc command the host
    /// hasn't executed yet (see [`Self::begin_pending_send`]).
    pending_sends: HashMap<String, PendingSend>,
    /// The in-flight send's attachment upload, when it has one.
    upload_progress: Option<UploadProgress>,
    /// Written by the changes pane, read by the composer.
    diff_comments: HashMap<String, Vec<DiffComment>>,
    /// This engine's device id (from the EngineInfo attachment boundary;
    /// `None` until the engine connects — views degrade gracefully).
    pub local_device_id: Option<String>,
    /// Data directory (`ui-settings.json`, `composer-defaults.json`); set at
    /// bootstrap so child views can persist small preference files.
    pub data_dir: Option<PathBuf>,
    engine: Option<EngineHandle>,
    watch_tasks: Vec<Task<()>>,
    transcript_task: Option<Task<()>>,
    change_requests: ChangeRequestClientState,
    change_request_tasks: HashMap<ChangeRequestWatchKey, Task<()>>,
    change_requests_visible: bool,
    /// SUBAGENT transcripts keyed by subagent doc id (the right pane's
    /// subagent tabs read these). Independent of `selected_chat`: a tab's
    /// feed must survive chat switches — the tab itself is what scopes it.
    sub_transcripts: HashMap<String, Vec<SessionMessageEntry>>,
    /// One watch task per live subagent doc (single-flight per key).
    /// Dropping a task cancels the engine-side watch and unpins the doc from
    /// the engine LRU — closing a tab MUST go through
    /// [`Self::unwatch_subagent_doc`].
    sub_watch_tasks: HashMap<String, Task<()>>,
    /// Live provider-retry notices of watched subagent docs, keyed like
    /// `sub_transcripts` and dropped the same way `turn_retry` is: when
    /// that doc's frames resume.
    sub_retries: HashMap<String, TurnRetryNotice>,
    /// Task watches (dynamic-orchestration): the selected chat's
    /// task-collection subscription and any open task views' message
    /// subscriptions, keyed per root chat and per (root chat, task). The
    /// behavior — lifetimes, generations, failure postures — lives in
    /// [`crate::shell::task_state`].
    pub(crate) tasks: TaskWatchState,
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

/// The one failure text for "no engine handle" — shared by every
/// `engine()` guard site, and matched by the composer's offline styling
/// (amber vs red, `composer.rs`) instead of each site re-spelling the
/// literal. Translated at read time so every guard site flips languages
/// together; the composer's equality check compares this same output, and
/// stays correct per-render (the locale cannot change mid-render — a
/// switch lands between frames).
pub(crate) fn engine_not_connected() -> std::borrow::Cow<'static, str> {
    crate::i18n::t!("notifications_status.engine_not_connected")
}

impl AppState {
    pub fn new() -> Self {
        Self {
            connection: ConnectionStatus::Connecting,
            workspace_scope: None,
            auth: None,
            connectivity: holt_proto::Connectivity::default(),
            update: holt_proto::UpdateStatus::default(),
            spaces: Vec::new(),
            routines: Vec::new(),
            background_processes: Vec::new(),
            chats: Vec::new(),
            sessions: Vec::new(),
            selected_space: None,
            selected_chat: None,
            transcript: Vec::new(),
            transcript_replayed: false,
            turn_retry: None,
            transcript_watch_generation: 0,
            message_queue: None,
            message_queue_task: None,
            chat_usage: None,
            chat_usage_task: None,
            context_preview_pending: None,
            turn_change_sets: HashMap::new(),
            turn_restores: HashMap::new(),
            turn_change_set_task: None,
            echoes: HashMap::new(),
            pending_sends: HashMap::new(),
            upload_progress: None,
            diff_comments: HashMap::new(),
            local_device_id: None,
            data_dir: None,
            engine: None,
            watch_tasks: Vec::new(),
            transcript_task: None,
            change_requests: ChangeRequestClientState::default(),
            change_request_tasks: HashMap::new(),
            change_requests_visible: true,
            sub_transcripts: HashMap::new(),
            sub_watch_tasks: HashMap::new(),
            sub_retries: HashMap::new(),
            tasks: TaskWatchState::default(),
            auto_selected: false,
            chats_synced: false,
            spaces_synced: false,
            pending_deep_link: None,
            deep_link_notice: None,
        }
    }

    /// The selected chat, or `""` on the new-chat canvas. Identical to the
    /// composer's own attachment/draft key, so a comment written before the
    /// first send survives the chat being minted.
    pub fn composer_key(&self) -> String {
        self.selected_chat.clone().unwrap_or_default()
    }

    pub fn diff_comments(&self, key: &str) -> &[DiffComment] {
        self.diff_comments
            .get(key)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    pub fn add_diff_comment(&mut self, key: &str, comment: DiffComment) {
        self.diff_comments
            .entry(key.to_string())
            .or_default()
            .push(comment);
    }

    pub fn remove_diff_comment(&mut self, key: &str, id: &str) {
        if let Some(list) = self.diff_comments.get_mut(key) {
            list.retain(|c| c.id != id);
            if list.is_empty() {
                self.diff_comments.remove(key);
            }
        }
    }

    pub fn take_diff_comments(&mut self, key: &str) -> Vec<DiffComment> {
        self.diff_comments.remove(key).unwrap_or_default()
    }

    pub fn purge_diff_comments(&mut self, key: &str) {
        self.diff_comments.remove(key);
    }

    // ---- reducers (pure) ----

    /// Apply a registry snapshot, returning true only when the selected chat
    /// gains its first local row and its deferred watches need retargeting.
    pub fn apply_chats(&mut self, mut chats: Vec<Chat>) -> bool {
        let selected_was_registered = self
            .selected_chat
            .as_deref()
            .is_some_and(|id| self.chats.iter().any(|chat| chat.id == id));
        // The selected chat's previous Space, captured before this frame
        // replaces the rows: a session-worktree migration (ADR-session-worktrees-are-chat-owned-isolation) re-parents
        // the chat mid-life and the selection follows that CHANGE — and only
        // that change, so ordinary watch frames never move the project pick.
        let selected_previous_space = self
            .selected_chat
            .as_deref()
            .and_then(|id| self.chats.iter().find(|c| c.id == id))
            .and_then(|c| c.space_id.clone());
        sort_chats(&mut chats);
        self.chats = chats;
        self.chats_synced = true;
        // The selected chat must stay a visible one: archived threads have no
        // surface to view them (Settings only lists them for unarchiving), so
        // a chat that vanished (deleted elsewhere) or became archived drops
        // selection + transcript alike.
        let selected_visible = self
            .selected_chat
            .as_deref()
            .and_then(|id| self.chats.iter().find(|c| c.id == id))
            .is_some_and(|chat| !chat.archived);
        if !selected_visible {
            self.selected_chat = None;
            self.transcript.clear();
            self.transcript_replayed = false;
            self.transcript_task = None;
            self.chat_usage = None;
            self.chat_usage_task = None;
            self.message_queue = None;
            self.message_queue_task = None;
            self.turn_change_sets.clear();
            self.turn_restores.clear();
            self.turn_change_set_task = None;
            self.turn_retry = None;
            // The selected root's task-list watch follows the same fate; the
            // per-root caches stay (an archived chat's tasks still exist and
            // a deleted root's entry is unreachable).
            self.tasks.drop_list_watch();
        } else if let Some(chat) = self
            .selected_chat
            .as_deref()
            .and_then(|id| self.chats.iter().find(|c| c.id == id))
            && chat.space_id != selected_previous_space
        {
            // A chat implies its space; the Home space covers project-less
            // rows (ADR-home-space-for-project-less-chats), so a dangling `None` just leaves the pick.
            if let Some(space_id) = chat.space_id.clone() {
                self.selected_space = Some(space_id);
            }
        }
        selected_visible && !selected_was_registered
    }

    pub fn apply_sessions(&mut self, sessions: Vec<Session>) {
        self.sessions = sessions;
    }

    pub fn apply_routines(&mut self, routines: Vec<holt_proto::RoutineView>) {
        self.routines = routines;
    }

    pub fn apply_background_processes(
        &mut self,
        processes: Vec<holt_rpc::background::BackgroundProcessStatus>,
    ) {
        self.background_processes = processes;
    }

    /// An exited process leaves the list on its own
    /// (ADR-background-exited-rows-leave-the-list): every exited process
    /// row of the frame just applied gets a `RemoveBackgroundProcess`, and
    /// the engine's own bump delivers the frame without it. Nothing is
    /// dropped locally — a refused remove leaves the row and its × for a
    /// retry, and the next frame tries again. A workflow row is never
    /// touched: a run leaves the list when it settles.
    fn remove_exited_background_processes(&mut self, cx: &mut Context<Self>) {
        let Some(handle) = self.engine.clone() else {
            return;
        };
        let exited: Vec<String> = self
            .background_processes
            .iter()
            .filter(|row| {
                !row.running && row.kind == holt_rpc::background::BackgroundProcessKind::Process
            })
            .map(|row| row.process_id.clone())
            .collect();
        for process_id in exited {
            let handle = handle.clone();
            cx.spawn(async move |_, _| {
                let params = serde_json::json!({ "processId": process_id });
                if let Err(err) = handle
                    .client()
                    .call(methods::REMOVE_BACKGROUND_PROCESS, params)
                    .await
                {
                    tracing::warn!(process = %process_id, error = %err, "RemoveBackgroundProcess failed");
                }
            })
            .detach();
        }
    }

    pub fn apply_spaces(&mut self, mut spaces: Vec<Space>) {
        sort_spaces(&mut spaces);
        self.spaces = spaces;
        self.spaces_synced = true;
        // Heal a vanished selection (project deleted elsewhere): fall back to
        // the first project in display order; its chats died with it, so a
        // matching chat selection is healed by the accompanying chats frame
        // (`apply_chats`).
        if let Some(selected) = &self.selected_space
            && !self.spaces.iter().any(|s| &s.id == selected)
        {
            self.selected_space = self.first_space_id();
        }
        // First frame with no selection yet: pick the first space (the
        // boot-ensured Home space guarantees one exists) so the canvas
        // never boots without a working directory.
        if self.selected_space.is_none() {
            self.selected_space = self.first_space_id();
        }
    }

    /// First project in display order — the canvas fallback when no (valid)
    /// selection exists.
    fn first_space_id(&self) -> Option<String> {
        self.spaces_sorted().first().map(|s| s.id.clone())
    }

    /// Optimistic local echo of a `setChatConfig` mutate: stamp the row now so
    /// the chips update on click; the next chats watch frame carries the same
    /// value once the engine applies the LWW write.
    pub fn apply_chat_config(&mut self, chat_id: &str, config: holt_proto::ChatConfig) {
        if let Some(chat) = self.chats.iter_mut().find(|c| c.id == chat_id) {
            chat.config = Some(config);
        }
    }

    pub fn apply_connectivity(&mut self, connectivity: holt_proto::Connectivity) {
        self.connectivity = connectivity;
    }

    pub fn apply_update_status(&mut self, update: holt_proto::UpdateStatus) {
        self.update = update;
    }

    /// A `CheckUpdate` reply folded in without clobbering the download
    /// phase: the reply is a snapshot taken when its round ended, which can
    /// predate a `Downloading` frame the watch already delivered.
    pub fn apply_update_check(&mut self, status: holt_proto::UpdateStatus) {
        self.update.available = status.available;
        self.update.managed = status.managed;
    }

    /// One scheduled provider retry arrived for a chat's live Turn. Stored
    /// only when it belongs to the selected chat — a notice for a background
    /// chat must not flash its chip after the user switches to it late;
    /// apply_transcript_frame drops the notice when frames resume. A
    /// watched subagent doc keeps its own notice for its tab.
    pub fn apply_turn_retry(&mut self, notice: TurnRetryNotice) {
        if Some(&notice.chat_id) == self.selected_chat.as_ref() {
            self.turn_retry = Some(notice);
        } else if self.sub_transcripts.contains_key(&notice.chat_id) {
            self.sub_retries.insert(notice.chat_id.clone(), notice);
        }
    }

    /// RetryTurnNow was accepted for one backoff: that banner's wait is
    /// over even before the first resumed transcript frame arrives to
    /// perform the ordinary clear. Only that backoff's — the next failure
    /// may have armed another while the click was on its way, and that
    /// banner still has a wait to show.
    pub fn clear_turn_retry(&mut self, chat_id: &str, retry_id: u64) {
        if self
            .turn_retry
            .as_ref()
            .is_some_and(|notice| notice.chat_id == chat_id && notice.retry_id == retry_id)
        {
            self.turn_retry = None;
        }
        if self
            .sub_retries
            .get(chat_id)
            .is_some_and(|notice| notice.retry_id == retry_id)
        {
            self.sub_retries.remove(chat_id);
        }
    }

    /// Is this chat's delivery path degraded — will a send QUEUE rather than
    /// reach its executor promptly? Locally-hosted chats are never degraded
    /// (a queued command executes on this device even fully offline); any
    /// other chat degrades when the OS says offline or its own edge room is
    /// down.
    pub fn chat_delivery_degraded(&self, chat_id: &str) -> bool {
        use holt_proto::ConnectivityState as S;
        if self.connectivity.state == S::Disabled {
            return false;
        }
        let Some(chat) = self.chats.iter().find(|c| c.id == chat_id) else {
            // Unknown chat (a just-minted canvas send): only the global
            // state can speak.
            return self.connectivity.state == S::Offline;
        };
        if Some(chat.device_id.as_str()) == self.local_device_id.as_deref() {
            return false;
        }
        if self.connectivity.state == S::Offline {
            return true;
        }
        match self
            .connectivity
            .chats
            .iter()
            .find(|c| c.chat_id == chat_id)
        {
            Some(net) => !net.connected,
            None => self.connectivity.state != S::Connected,
        }
    }

    /// A send is queued: in flight AND its delivery path is degraded — the
    /// honest badge is "Queued", not a Working spinner.
    pub fn send_queued(&self, chat_id: &str, now: DateTime<Utc>) -> bool {
        self.send_pending(chat_id, now) && self.chat_delivery_degraded(chat_id)
    }

    pub fn apply_auth(&mut self, auth: AuthState) {
        self.auth = Some(auth);
    }

    /// Tolerant AuthStatus frame reducer (see [`parse_auth_state`]).
    pub fn apply_auth_value(&mut self, value: serde_json::Value) {
        match parse_auth_state(&value) {
            Some(auth) => self.apply_auth(auth),
            None => tracing::warn!("dropping unrecognized AuthStatus frame"),
        }
    }

    /// The signed-in user, if the engine reports one.
    pub fn auth_user(&self) -> Option<&holt_proto::UserProfile> {
        match self.auth.as_ref()? {
            AuthState::SignedIn { user, .. } | AuthState::NeedsOrganization { user } => Some(user),
            AuthState::SignedOut => None,
        }
    }

    pub fn apply_transcript(&mut self, entries: Vec<SessionMessageEntry>) {
        // Doc frames supersede optimistic echoes carrying the same id.
        if let Some(chat_id) = self.selected_chat.as_deref()
            && let Some(echoes) = self.echoes.get_mut(chat_id)
        {
            echoes.retain(|echo| !entries.iter().any(|e| e.id == echo.id));
        }
        self.transcript = entries;
        self.transcript_replayed = true;
        self.ack_pending_send_from_transcript();
    }

    /// One `WatchTurnChangeSet` frame for the selected chat (ADR-turn-change-sets-and-review): the
    /// live current Turn's moving set, or a settled Turn's frozen final —
    /// success, failure, and interruption all settle to a final set. A final
    /// set is immutable: later frames for the same Turn never move it. An
    /// empty set renders no card — a live one that was never shown stores
    /// nothing, and a final one that emptied out (net zero at settle)
    /// retires the live card it replaces. Empty retires even a frozen
    /// final: the engine emits one only when the Turn's set is void — a
    /// net-zero settle, or a pruned Turn's retraction.
    pub fn apply_turn_change_set(&mut self, change_set: holt_proto::TurnChangeSet) {
        if change_set.files.is_empty() {
            self.turn_change_sets.remove(&change_set.message_id);
            self.turn_restores.remove(&change_set.message_id);
            return;
        }
        if self
            .turn_change_sets
            .get(&change_set.message_id)
            .is_some_and(|existing| existing.phase == holt_proto::TurnChangeSetPhase::Final)
        {
            return;
        }
        self.turn_restores.remove(&change_set.message_id);
        self.turn_change_sets
            .insert(change_set.message_id.clone(), change_set);
    }

    /// After the transcript's opening reset (chat open, restart, reconnect),
    /// fetch each Turn's persisted change set by its opening entry id — the
    /// restore path the engine's `GetTurnChangeSet` serves. "No turn
    /// recorded" is the common answer (pre-feature Turns, a non-Git history)
    /// and simply leaves that Turn without a card.
    fn restore_turn_change_sets(&mut self, cx: &mut Context<Self>) {
        let Some(handle) = self.engine.clone() else {
            return;
        };
        let Some(chat_id) = self.selected_chat.clone() else {
            return;
        };
        let turn_ids: Vec<String> = self
            .transcript
            .iter()
            .filter(|entry| entry.starts_turn())
            .map(|entry| entry.id.clone())
            .collect();
        if turn_ids.is_empty() {
            return;
        }
        cx.spawn(async move |this, cx| {
            for message_id in turn_ids {
                let params = serde_json::json!({ "chatId": chat_id, "messageId": message_id });
                let Ok(value) = handle
                    .client()
                    .call(methods::GET_TURN_CHANGE_SET, params)
                    .await
                else {
                    continue;
                };
                let Ok(holt_proto::TurnChangeSetReply::Captured(change_set)) =
                    serde_json::from_value(value)
                else {
                    continue;
                };
                let _ = this.update(cx, |state, cx| {
                    if state.selected_chat.as_deref() == Some(chat_id.as_str()) {
                        state.apply_turn_change_set(change_set);
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    /// Apply a `WatchDocMessages` delta frame in place. `Err` = this copy has
    /// diverged; the watch task resubscribes for a fresh reset.
    pub fn apply_transcript_frame(
        &mut self,
        frame: TranscriptFrame,
    ) -> Result<(), TranscriptDesync> {
        let is_reset = matches!(&frame, TranscriptFrame::Reset { .. });
        holt_doc::apply_transcript_frame(&mut self.transcript, frame)?;
        if is_reset {
            self.transcript_replayed = true;
        }
        // Frames resumed, so any live retry is over: the request is
        // producing again, or the Turn settled (its error/status frame is
        // this frame). Stale chips must never outlive the failure.
        self.turn_retry = None;
        if let Some(chat_id) = self.selected_chat.as_deref()
            && let Some(echoes) = self.echoes.get_mut(chat_id)
        {
            let transcript = &self.transcript;
            echoes.retain(|echo| !transcript.iter().any(|e| e.id == echo.id));
        }
        self.ack_pending_send_from_transcript();
        Ok(())
    }

    /// A subagent doc's current transcript copy (empty until its watch's
    /// replay frame lands, or its frozen snapshot is set).
    pub fn sub_transcript(&self, doc_id: &str) -> &[SessionMessageEntry] {
        self.sub_transcripts
            .get(doc_id)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    /// The doc copy behind an override key, when the store holds one —
    /// the read half [`crate::shell::task_state`]'s override accessor
    /// unions with the task views.
    pub(crate) fn sub_transcript_rows(&self, doc_id: &str) -> Option<&[SessionMessageEntry]> {
        self.sub_transcripts.get(doc_id).map(|v| v.as_slice())
    }

    /// A subagent doc's live provider-retry notice, if it is backing off.
    pub fn sub_retry(&self, doc_id: &str) -> Option<&TurnRetryNotice> {
        self.sub_retries.get(doc_id)
    }

    /// Is any retry chip live — the selected chat backing off, or a watched
    /// subagent doc? Their countdown labels are clock-derived, so the shell's
    /// one-second ticker reads this to keep repainting while one is up.
    pub fn any_retry_pending(&self) -> bool {
        self.turn_retry.is_some() || !self.sub_retries.is_empty()
    }

    /// Watch a SUBAGENT doc (`WatchDocMessages` works for any doc id).
    /// Single-flight per key; a frozen snapshot already in place wins — the
    /// watch would race the (complete) blob with a possibly-purged live doc.
    pub fn watch_subagent_doc(&mut self, doc_id: String, cx: &mut Context<Self>) {
        if self.sub_watch_tasks.contains_key(&doc_id) {
            return;
        }
        let Some(handle) = self.engine.clone() else {
            return;
        };
        self.sub_transcripts.entry(doc_id.clone()).or_default();
        let task = spawn_subagent_watch(cx, handle, doc_id.clone());
        self.sub_watch_tasks.insert(doc_id, task);
    }

    /// Tab closed: drop the watch task (cancels the engine-side watch and
    /// unpins the doc from the engine LRU) and the rows.
    pub fn unwatch_subagent_doc(&mut self, doc_id: &str) {
        self.sub_watch_tasks.remove(doc_id);
        self.sub_transcripts.remove(doc_id);
        self.sub_retries.remove(doc_id);
    }

    /// Frozen-blob path: the finished subagent's uploaded transcript, no
    /// watch needed (and any in-flight watch is superseded).
    pub fn set_subagent_snapshot(&mut self, doc_id: String, entries: Vec<SessionMessageEntry>) {
        self.sub_watch_tasks.remove(&doc_id);
        self.sub_retries.remove(&doc_id);
        self.sub_transcripts.insert(doc_id, entries);
    }

    /// Add an optimistic user echo (composer send path).
    pub fn push_echo(&mut self, chat_id: &str, entry: SessionMessageEntry) {
        let echoes = self.echoes.entry(chat_id.to_string()).or_default();
        if !echoes.iter().any(|e| e.id == entry.id) {
            echoes.push(entry);
        }
    }

    /// Drop an echo (send failed — the prompt returns to the draft).
    pub fn remove_echo(&mut self, chat_id: &str, message_id: &str) {
        if let Some(echoes) = self.echoes.get_mut(chat_id) {
            echoes.retain(|e| e.id != message_id);
        }
    }

    /// Composer send fired: overlay the chat as Working until the host writes
    /// the user message back into the transcript (or the TTL lapses). A remote
    /// send has no live session row until the host drains the queued command —
    /// that gap read as "no live run" and flashed the Completed dot, and any
    /// phantom Working→Idle edge in it rang the done-chime on send (user
    /// report 2026-08-05).
    pub fn begin_pending_send(&mut self, chat_id: &str, message_id: &str, now: DateTime<Utc>) {
        self.pending_sends.insert(
            chat_id.to_string(),
            PendingSend {
                message_id: message_id.to_string(),
                started: now,
            },
        );
    }

    /// Send failed — drop the overlay so the dot tells the truth again. Only
    /// removes the overlay this message started: a quick resend must not lose
    /// its own overlay to the first send's failure cleanup.
    pub fn end_pending_send(&mut self, chat_id: &str, message_id: &str) {
        if self
            .pending_sends
            .get(chat_id)
            .is_some_and(|p| p.message_id == message_id)
        {
            self.pending_sends.remove(chat_id);
        }
    }

    /// Attachment upload starting: expose its progress to the working label.
    pub fn begin_upload_progress(
        &mut self,
        total: u64,
        done: std::sync::Arc<std::sync::atomic::AtomicU64>,
    ) {
        self.upload_progress = Some(UploadProgress { done, total });
    }

    /// Upload leg over (success or failure) — the label goes back to plain
    /// send/working wording.
    pub fn end_upload_progress(&mut self) {
        self.upload_progress = None;
    }

    /// Percent of the in-flight attachment upload, clamped to 99 — the last
    /// point belongs to the commit + queue, so "100% but still spinning"
    /// never shows. `None` when no upload is in flight (or it's empty).
    pub fn upload_progress_percent(&self) -> Option<u8> {
        let progress = self.upload_progress.as_ref()?;
        if progress.total == 0 {
            return None;
        }
        let done = progress
            .done
            .load(std::sync::atomic::Ordering::Relaxed)
            .min(progress.total);
        Some(((done * 100) / progress.total).min(99) as u8)
    }

    /// Is a send still in flight for this chat (unacked)? Inside the grace
    /// window normally; while the chat's delivery path is degraded the
    /// overlay holds indefinitely — the truth IS "Queued", and silently
    /// expiring back to Idle left a queued send with no visible trace at
    /// all (the 30s→silence hole, 2026-08-19).
    pub fn send_pending(&self, chat_id: &str, now: DateTime<Utc>) -> bool {
        self.pending_sends.get(chat_id).is_some_and(|p| {
            now.signed_duration_since(p.started).num_milliseconds() <= UNDELIVERED_GRACE_MS
                || self.chat_delivery_degraded(chat_id)
        })
    }

    /// The send has sat unadopted past the grace window: surface the
    /// EXPLICIT failed state ("Not delivered — retry") instead of either
    /// faking progress or silently forgetting the send ever happened.
    pub fn send_undelivered(&self, chat_id: &str, now: DateTime<Utc>) -> bool {
        self.pending_sends.get(chat_id).is_some_and(|p| {
            now.signed_duration_since(p.started).num_milliseconds() > UNDELIVERED_GRACE_MS
        })
    }

    /// Retry pressed: restart the grace clock so the overlay returns to its
    /// Sending/Queued phase while the re-kicked delivery runs.
    pub fn retry_pending_send(&mut self, chat_id: &str, now: DateTime<Utc>) {
        if let Some(p) = self.pending_sends.get_mut(chat_id) {
            p.started = now;
        }
    }

    /// When the in-flight send (if any, inside the TTL) was fired — the
    /// elapsed-timer base while the overlay reads as Working. The session
    /// row's `started_at` still belongs to the PREVIOUS turn during this
    /// window, and showing it made a fresh send open at the old turn's
    /// half-hour mark.
    pub fn pending_send_started(&self, chat_id: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.pending_sends
            .get(chat_id)
            .filter(|p| {
                now.signed_duration_since(p.started).num_milliseconds() <= UNDELIVERED_GRACE_MS
                    || self.chat_delivery_degraded(chat_id)
            })
            .map(|p| p.started)
    }

    /// The host executed the queued command iff the sent message's id showed
    /// up in the transcript (it writes the message before — causally with —
    /// the Working status; sessions.rs dispatch paths).
    fn ack_pending_send_from_transcript(&mut self) {
        if let Some(chat_id) = self.selected_chat.as_deref()
            && let Some(pending) = self.pending_sends.get(chat_id)
            && self.transcript.iter().any(|e| e.id == pending.message_id)
        {
            self.pending_sends.remove(chat_id);
        }
    }

    /// Unconfirmed echoes for the selected chat, in send order.
    pub fn pending_echoes(&self) -> &[SessionMessageEntry] {
        self.selected_chat
            .as_deref()
            .and_then(|id| self.echoes.get(id))
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    // ---- queries ----

    /// Non-archived chats in sidebar order.
    pub fn visible_chats(&self) -> impl Iterator<Item = &Chat> {
        self.chats.iter().filter(|c| !c.archived)
    }

    pub fn selected_space_row(&self) -> Option<&Space> {
        let id = self.selected_space.as_deref()?;
        self.spaces.iter().find(|s| s.id == id)
    }

    /// Whether the send target (the selected chat, else the canvas pick)
    /// is the Home space — where `/init` has no repository to bootstrap
    /// (ADR-home-space-for-project-less-chats).
    pub fn target_in_home_space(&self) -> bool {
        match self.selected_chat_row() {
            Some(chat) => chat.space_id.as_deref() == Some(HOME_SPACE_ID),
            None => self
                .selected_space_row()
                .is_some_and(|space| space.id == HOME_SPACE_ID),
        }
    }

    pub fn space_row(&self, space_id: &str) -> Option<&Space> {
        self.spaces.iter().find(|s| s.id == space_id)
    }

    /// Spaces in display order — case-insensitive alphabetical, the order
    /// both space selectors (sidebar filter, composer picker) list rows in.
    /// Ties break on id so the order is stable across renders.
    pub fn spaces_sorted(&self) -> Vec<&Space> {
        let mut spaces: Vec<&Space> = self.spaces.iter().collect();
        spaces.sort_by_key(|s| (s.display_name().to_lowercase(), s.id.clone()));
        spaces
    }

    pub fn space_for_chat(&self, chat: &Chat) -> Option<&Space> {
        self.space_row(chat.space_id.as_deref()?)
    }

    /// Non-archived chats of a space in tab (creation) order. Chats with a
    /// dangling/missing `space_id` are invisible by construction.
    pub fn chats_in_space(&self, space_id: &str) -> Vec<&Chat> {
        let mut chats: Vec<&Chat> = self
            .visible_chats()
            .filter(|c| c.space_id.as_deref() == Some(space_id))
            .collect();
        sort_tabs(&mut chats);
        chats
    }

    /// Does the selected space's folder have git? Drives the branch picker and
    /// the diff sidebar (owner-stamped, synced — no RPC).
    pub fn selected_space_git(&self) -> bool {
        self.selected_space_row().is_some_and(|s| s.git_detected)
    }

    /// Full display status for a chat (tab dots, Active list). A send in
    /// flight ([`Self::begin_pending_send`]) reads as Working — the queued
    /// command is as good as running.
    pub fn display_status_for(&self, chat: &Chat, now: DateTime<Utc>) -> ChatIndicator {
        if self.send_pending(&chat.id, now) {
            return ChatIndicator::Working;
        }
        display_status(chat, self.session_for(&chat.id), now)
    }

    /// The sidebar's Sessions list: every non-archived chat of a LIVE space,
    /// on any device — idle included — in pure recency order (status drives
    /// the dot, never the position; see [`sort_active`]).
    pub fn overview_chats(&self, now: DateTime<Utc>) -> Vec<(ChatIndicator, &Chat)> {
        let mut rows: Vec<(ChatIndicator, &Chat)> = self
            .visible_chats()
            // A live space row is guaranteed (ADR-home-space-for-project-less-chats: the Home space backs
            // project-less chats); a dangling id hides the row.
            .filter(|c| {
                c.space_id
                    .as_deref()
                    .is_some_and(|id| self.space_row(id).is_some())
            })
            .map(|c| (self.display_status_for(c, now), c))
            .collect();
        sort_active(&mut rows);
        // A Routine's runs fold into its latest one (Recent stays readable
        // under an hourly Routine); the row counts the rest.
        let mut seen = HashSet::new();
        rows.retain(|(_, chat)| match &chat.routine_run {
            Some(marker) => seen.insert(marker.routine_id.clone()),
            None => true,
        });
        rows
    }

    /// How many unarchived run chats `routine_id` has — the count a folded
    /// Recent row shows.
    pub fn routine_run_count(&self, routine_id: &str) -> usize {
        self.visible_chats()
            .filter(|chat| {
                chat.routine_run
                    .as_ref()
                    .is_some_and(|marker| marker.routine_id == routine_id)
            })
            .count()
    }

    /// The sidebar's active list exactly as it is drawn: [`Self::overview_chats`]
    /// narrowed to the current project filter. The jump shortcuts and their
    /// hints both count positions here, so neither can drift from the rows on
    /// screen.
    pub fn sidebar_chats(
        &self,
        now: DateTime<Utc>,
        space_filter: Option<&str>,
    ) -> Vec<(ChatIndicator, &Chat)> {
        self.overview_chats(now)
            .into_iter()
            .filter(|(_, chat)| match space_filter {
                Some(space_id) => chat.space_id.as_deref() == Some(space_id),
                None => true,
            })
            .collect()
    }

    pub fn session_for(&self, chat_id: &str) -> Option<&Session> {
        self.sessions.iter().find(|s| s.chat_id == chat_id)
    }

    /// Staleness-checked status dot for a chat row. A send in flight reads as
    /// Working (see [`Self::display_status_for`]).
    pub fn indicator_for(&self, chat_id: &str, now: DateTime<Utc>) -> Indicator {
        if self.send_pending(chat_id, now) {
            return Indicator::Working;
        }
        effective_indicator(self.session_for(chat_id), now)
    }

    pub fn selected_chat_row(&self) -> Option<&Chat> {
        let id = self.selected_chat.as_deref()?;
        self.chats.iter().find(|c| c.id == id)
    }

    /// A chat row by id — for surfaces that pinned their chat at open (the
    /// Git panel's diff totals) instead of following the live selection.
    pub fn chat_row(&self, id: &str) -> Option<&Chat> {
        self.chats.iter().find(|c| c.id == id)
    }

    /// The working directory skills resolve against: the selected chat's
    /// own cwd, else the picked space's folder (the project skill root
    /// derives from it). Shared by the composer's `/` popup and the
    /// Settings Skills page.
    pub fn skills_cwd(&self) -> Option<String> {
        self.selected_chat_row()
            .and_then(|chat| chat.cwd.clone())
            .or_else(|| self.selected_space_row().map(|space| space.path.clone()))
    }

    /// The root a workspace path search (`SearchFiles`) runs against for
    /// the current selection — the engine's own resolution order: the
    /// selected chat's cwd, else THAT chat's space's path, else the
    /// selected space's path. Tilde-expanded, ready to join root-relative
    /// results against. The `@` mention popup and the find-file palette
    /// share it so their selector and join root can never disagree.
    pub fn search_root(&self) -> Option<PathBuf> {
        let root = match self.selected_chat_row() {
            Some(chat) => chat.cwd.clone().or_else(|| {
                chat.space_id
                    .as_deref()
                    .and_then(|space_id| self.space_row(space_id))
                    .map(|space| space.path.clone())
            }),
            None => self.selected_space_row().map(|space| space.path.clone()),
        }?;
        Some(crate::path_refs::expand_home(&root))
    }

    /// The RPC selector for a workspace path search of the current
    /// selection: the chat when one is selected (its working directory IS
    /// the root), else the space. The twin of [`Self::search_root`] — the
    /// pair always describes one owner.
    pub fn search_selector(&self) -> Option<SearchSelector> {
        if let Some(chat) = self.selected_chat_row() {
            Some(SearchSelector::Chat(chat.id.clone()))
        } else {
            self.selected_space_row()
                .map(|space| SearchSelector::Space(space.id.clone()))
        }
    }

    /// The chat the Archive session shortcut acts on: the selected one, unless
    /// it is already archived. The shortcut archives and never unarchives, so
    /// an archived chat is left alone. Pure.
    pub fn archivable_selected_chat(&self) -> Option<&str> {
        self.selected_chat_row()
            .filter(|chat| !chat.archived)
            .map(|chat| chat.id.as_str())
    }

    /// Latest valid PR for a chat, rechecked against device, checkout, cwd and branch.
    pub fn change_request_for_chat(&self, chat: &Chat) -> Option<&ChangeRequestSummary> {
        self.change_requests
            .change_request_for_chat(chat, &self.spaces)
    }

    pub fn gate(&self) -> GatePhase {
        gate_phase(&self.connection, self.workspace_scope, self.auth.as_ref())
    }

    pub fn engine(&self) -> Option<&EngineHandle> {
        self.engine.as_ref()
    }

    /// Drop every account-scoped view and subscription after its runtime has
    /// stopped. The next bootstrap must never render rows from the previous
    /// account while the local profile is opening.
    pub fn prepare_runtime_replacement(&mut self, cx: &mut Context<Self>) {
        self.engine = None;
        self.watch_tasks.clear();
        self.transcript_task = None;
        self.chat_usage = None;
        self.chat_usage_task = None;
        // The in-flight preview belongs to the dropped runtime; leaving it
        // set would block the same chat's next preview under the new engine.
        self.context_preview_pending = None;
        self.message_queue = None;
        self.message_queue_task = None;
        self.turn_change_sets.clear();
        self.turn_restores.clear();
        self.turn_change_set_task = None;
        self.turn_retry = None;
        self.change_request_tasks.clear();
        self.change_requests = ChangeRequestClientState::default();
        self.connection = ConnectionStatus::Connecting;
        self.workspace_scope = None;
        self.auth = None;
        self.spaces.clear();
        self.chats.clear();
        self.sessions.clear();
        self.routines.clear();
        self.selected_space = None;
        self.selected_chat = None;
        self.auto_selected = false;
        self.chats_synced = false;
        self.spaces_synced = false;
        self.transcript.clear();
        self.transcript_replayed = false;
        self.transcript_watch_generation = self.transcript_watch_generation.wrapping_add(1);
        self.echoes.clear();
        self.pending_sends.clear();
        self.upload_progress = None;
        self.local_device_id = None;
        // Task watches belong to the replaced runtime: no subscription or
        // cached frame of the old engine may survive into the new one.
        self.tasks.reset();
        cx.notify();
    }

    // ---- gpui glue ----

    /// Kick off (or retry) the engine bootstrap: probe → connect-or-embed on
    /// tokio, then attach subscriptions. Safe to call again after `Failed`.
    pub fn bootstrap(state: Entity<AppState>, config: EngineBootConfig, cx: &mut App) {
        let data_dir = config.data_dir.clone();
        state.update(cx, |s, cx| {
            s.connection = ConnectionStatus::Connecting;
            s.workspace_scope = None;
            s.auth = None;
            s.data_dir = Some(data_dir);
            cx.notify();
        });
        let boot = Tokio::spawn(cx, EngineHandle::bootstrap(config));
        cx.spawn(async move |cx| {
            let outcome = match boot.await {
                Ok(Ok(handle)) => Ok(handle),
                Ok(Err(err)) => Err(format!("{err:#}")),
                Err(join_err) => Err(join_err.to_string()),
            };
            // NB: at the pinned rev `Entity::update(&mut AsyncApp)` returns the
            // closure's value directly (no Result) — AsyncApp implements
            // AppContext like App does.
            state.update(cx, |s, cx| match outcome {
                Ok(handle) => s.attach_engine(handle, cx),
                Err(message) => {
                    tracing::error!(%message, "engine bootstrap failed");
                    s.connection = ConnectionStatus::Failed(message);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Wire the connected engine: mark Ready and start the standing watches.
    /// Methods the engine doesn't serve fail their subscribe and are skipped
    /// gracefully.
    fn attach_engine(&mut self, handle: EngineHandle, cx: &mut Context<Self>) {
        let engine_info = handle.engine_info();
        self.workspace_scope = Some(engine_info.workspace_scope);
        self.local_device_id = Some(engine_info.device_id.clone());
        self.engine = Some(handle.clone());
        let disabled_skills = crate::settings::current(cx).disabled_skills.clone();
        if !disabled_skills.is_empty() {
            let sync_handle = handle.clone();
            cx.spawn(async move |_, _| {
                crate::settings::skills::sync_disabled_skills(
                    sync_handle.client(),
                    disabled_skills,
                )
                .await;
            })
            .detach();
        }
        let mut watch_tasks = Vec::with_capacity(8);
        watch_tasks.extend([
            spawn_watch(
                cx,
                handle.clone(),
                methods::WATCH_SESSIONS,
                AppState::apply_sessions,
            ),
            spawn_chats_watch(cx, handle.clone()),
            spawn_watch(
                cx,
                handle.clone(),
                methods::WATCH_CONNECTIVITY,
                AppState::apply_connectivity,
            ),
            spawn_watch(
                cx,
                handle.clone(),
                methods::WATCH_TURN_RETRY,
                AppState::apply_turn_retry,
            ),
            spawn_watch(
                cx,
                handle.clone(),
                methods::WATCH_SPACES,
                AppState::apply_spaces,
            ),
            spawn_watch(
                cx,
                handle.clone(),
                methods::WATCH_ROUTINES,
                AppState::apply_routines,
            ),
            spawn_watch(
                cx,
                handle.clone(),
                methods::WATCH_BACKGROUND_PROCESSES,
                AppState::apply_background_processes,
            ),
            // Auth frames parse tolerantly — engine and proto tags differ today.
            spawn_watch(
                cx,
                handle.clone(),
                methods::AUTH_STATUS,
                AppState::apply_auth_value,
            ),
            spawn_watch(
                cx,
                handle.clone(),
                methods::UPDATE_STATUS,
                AppState::apply_update_status,
            ),
        ]);
        self.watch_tasks = watch_tasks;
        self.reconcile_change_request_watches(cx);
        // EngineInfo is part of the attachment boundary: views must know which
        // data profile they reached before they are allowed to render Ready.
        self.connection = ConnectionStatus::Ready;
        // Re-subscribe the transcript if a chat was already selected (reconnect path).
        if let Some(chat_id) = self.selected_chat.clone() {
            self.chat_usage = None;
            self.chat_usage_task = None;
            self.message_queue = None;
            self.message_queue_task = Some(spawn_message_queue_watch(
                cx,
                handle.clone(),
                chat_id.clone(),
            ));
            self.turn_change_set_task = Some(spawn_turn_change_set_watch(
                cx,
                handle.clone(),
                chat_id.clone(),
            ));
            self.chat_usage_task = Some(crate::chat_usage::spawn_watch(
                cx,
                handle.clone(),
                chat_id.clone(),
            ));
            self.transcript_watch_generation = self.transcript_watch_generation.wrapping_add(1);
            let generation = self.transcript_watch_generation;
            self.transcript_task = Some(spawn_transcript_watch(cx, handle, chat_id, generation));
            self.retarget_task_list_watch(cx);
        }
        cx.notify();
    }

    #[cfg(test)]
    /// Attach a fake engine over the in-memory transport so application-level
    /// tests can drive the typed-RPC contract (watch streams, replies)
    /// directly instead of assembling a `LocalEngine`.
    pub fn attach_test_engine(&mut self, client: RpcClient, cx: &mut Context<Self>) {
        struct TestBackend {
            client: RpcClient,
        }
        #[async_trait]
        impl EngineBackend for TestBackend {
            fn client(&self) -> &RpcClient {
                &self.client
            }
            fn mode(&self) -> EngineMode {
                EngineMode::InProcess
            }
            async fn shutdown(&self) {}
        }
        let handle = EngineHandle {
            inner: Arc::new(TestBackend { client }),
            engine_info: EngineInfo {
                device_id: "test-device".into(),
                workspace_scope: WorkspaceScope::Local,
            },
        };
        self.attach_engine(handle, cx);
    }

    fn reconcile_change_request_watches(&mut self, cx: &mut Context<Self>) {
        let Some(handle) = self.engine.clone() else {
            self.change_request_tasks.clear();
            return;
        };
        let targets = if self.change_requests_visible {
            desired_watch_targets(&self.chats, &self.spaces, |device| {
                !self.change_requests.is_supported(device)
            })
        } else {
            HashSet::new()
        };

        self.change_request_tasks
            .retain(|target, _| targets.contains(target));
        self.change_requests.retain_targets(&targets);

        for target in targets {
            if self.change_request_tasks.contains_key(&target) {
                continue;
            }
            let task = spawn_change_request_watch(cx, handle.clone(), target.clone());
            self.change_request_tasks.insert(target, task);
        }
    }

    pub fn set_change_requests_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.change_requests_visible != visible {
            self.change_requests_visible = visible;
            self.reconcile_change_request_watches(cx);
        }
    }

    pub fn open_deep_link(&mut self, url: &str, cx: &mut Context<Self>) {
        match crate::links::parse_holt_chat_link(url) {
            Ok(link) => {
                self.pending_deep_link = Some(link);
                self.apply_pending_deep_link(cx);
            }
            Err(error) => self.deep_link_notice = Some(error.to_string()),
        }
        cx.notify();
    }

    fn apply_pending_deep_link(&mut self, cx: &mut Context<Self>) {
        let Some(link) = self.pending_deep_link.clone() else {
            return;
        };
        let Some(locator) = crate::links::workspace_locator(
            self.workspace_scope,
            self.auth.as_ref(),
            self.local_device_id.as_deref(),
        ) else {
            return;
        };
        if locator != link.workspace {
            self.pending_deep_link = None;
            self.deep_link_notice =
                Some(crate::i18n::t!("notifications_status.deep_link.other_workspace").into());
            return;
        }
        if self.chats.iter().any(|chat| chat.id == link.chat_id) {
            self.pending_deep_link = None;
            self.select_chat(Some(link.chat_id), cx);
        } else if self.chats_synced {
            self.pending_deep_link = None;
            self.deep_link_notice =
                Some(crate::i18n::t!("notifications_status.deep_link.not_found").into());
        }
    }

    pub fn take_deep_link_notice(&mut self) -> Option<String> {
        self.deep_link_notice.take()
    }

    /// Select a chat (or clear). Swaps the per-chat doc-transcript subscription:
    /// dropping the old task drops its stream receiver, which cancels the doc
    /// watch server-side. Selecting a chat also lands in its space and marks it
    /// seen (a global-list click must switch the tab strip too).
    pub fn select_chat(&mut self, chat_id: Option<String>, cx: &mut Context<Self>) {
        if self.selected_chat == chat_id {
            // Re-selecting still clears a fresh "completed" badge.
            if let Some(id) = chat_id {
                self.mark_chat_seen(&id, cx);
            }
            return;
        }
        self.selected_chat = chat_id.clone();
        self.auto_selected = true;
        self.transcript.clear();
        self.transcript_replayed = false;
        self.transcript_watch_generation = self.transcript_watch_generation.wrapping_add(1);
        self.transcript_task = None;
        self.chat_usage = None;
        self.chat_usage_task = None;
        // The preview in flight belongs to the chat we are leaving.
        self.context_preview_pending = None;
        self.message_queue = None;
        self.message_queue_task = None;
        self.turn_change_sets.clear();
        self.turn_restores.clear();
        self.turn_change_set_task = None;
        // The dropped transcript watch can no longer clear a retry notice,
        // and the notice belongs to the chat we are leaving.
        self.turn_retry = None;
        if let Some(id) = chat_id.as_deref() {
            // A chat implies its space; `select_chat(None)` (the new-session
            // canvas) keeps the current space pick.
            if let Some(space_id) = self
                .chats
                .iter()
                .find(|c| c.id == id)
                .and_then(|chat| chat.space_id.clone())
            {
                self.selected_space = Some(space_id);
            }
            self.mark_chat_seen(id, cx);
        }
        if let (Some(chat_id), Some(handle)) = (chat_id, self.engine.clone()) {
            self.message_queue_task = Some(spawn_message_queue_watch(
                cx,
                handle.clone(),
                chat_id.clone(),
            ));
            self.turn_change_set_task = Some(spawn_turn_change_set_watch(
                cx,
                handle.clone(),
                chat_id.clone(),
            ));
            self.chat_usage_task = Some(crate::chat_usage::spawn_watch(
                cx,
                handle.clone(),
                chat_id.clone(),
            ));
            let generation = self.transcript_watch_generation;
            self.transcript_task = Some(spawn_transcript_watch(cx, handle, chat_id, generation));
        }
        // The task-list watch follows the selection like the other per-chat
        // watches. An unregistered new chat defers until its first chats row.
        self.retarget_task_list_watch(cx);
        cx.notify();
    }

    /// Select a project (the Home space included — ADR-home-space-for-project-less-chats's "Work
    /// outside a project"); the caller (shell) decides which chat to land on.
    pub fn select_space(&mut self, space_id: String, cx: &mut Context<Self>) {
        if self.selected_space.as_deref() == Some(space_id.as_str()) {
            cx.notify();
            return;
        }
        self.selected_space = Some(space_id);
        cx.notify();
    }

    /// Synced seen marker: only fires when the chat is currently unseen
    /// (idempotence — no mutate spam), stamps the local row optimistically so
    /// the LWW round-trip is invisible, and fire-and-forgets the mutate.
    /// Window-focus liveness sweep: ask the engine to probe every open room
    /// (workspace + chat docs). Fire-and-forget; each room ignores the hint
    /// unless it has been broadcast-quiet ≥30s, so spamming is harmless.
    pub fn probe_sync(&mut self, cx: &mut Context<Self>) {
        let Some(handle) = self.engine.clone() else {
            return;
        };
        cx.spawn(async move |_, _| {
            let params = serde_json::json!({});
            if let Err(err) = handle.client().call(methods::PROBE_SYNC, params).await {
                tracing::debug!(error = %err, "probe sync failed");
            }
        })
        .detach();
    }

    pub fn mark_chat_seen(&mut self, chat_id: &str, cx: &mut Context<Self>) {
        let Some(chat) = self.chats.iter_mut().find(|c| c.id == chat_id) else {
            return;
        };
        // Opening and reading a notified Chat retracts its outstanding
        // completion banner (ADR-turn-completion-is-an-engine-owned-event). Best-effort: platforms that cannot
        // retract a delivered notification no-op here and let it age out —
        // nothing surfaces in Holt either way.
        cx.dismiss_system_notification(chat_id).detach();
        if !chat.unseen() {
            return;
        }
        chat.last_seen_at = Some(Utc::now());
        cx.notify();
        let Some(handle) = self.engine.clone() else {
            return;
        };
        let chat_id = chat_id.to_string();
        cx.spawn(async move |_, _| {
            let params = serde_json::json!({ "op": "markChatSeen", "chatId": chat_id });
            if let Err(err) = handle.client().call(methods::MUTATE, params).await {
                tracing::warn!(chat = %chat_id, error = %err, "markChatSeen failed");
            }
        })
        .detach();
    }
}

/// Chats watch. Boot selection is the shell's job (it lands on the first
/// restored open tab, device-local state this entity can't see); this task
/// only pumps frames.
fn spawn_chats_watch(cx: &mut Context<AppState>, handle: EngineHandle) -> Task<()> {
    cx.spawn(async move |this, cx| {
        // Resubscribe loop (same contract as the transcript watch): a daemon
        // restart or RPC drop ends the stream, and a bare return here froze
        // the sidebar until app restart — new chats, renames and archives
        // from every device silently stopped arriving.
        loop {
            let mut rx = match handle
                .client()
                .subscribe(methods::WATCH_CHATS, serde_json::json!({}))
                .await
            {
                Ok(rx) => rx,
                Err(err) => {
                    tracing::debug!(error = %err, "chats watch unavailable; retrying");
                    if this.update(cx, |_, _| {}).is_err() {
                        return;
                    }
                    cx.background_executor()
                        .timer(WatchCoordinator::RETRY_DELAY)
                        .await;
                    continue;
                }
            };
            while let Some(value) = rx.recv().await {
                let parsed: Vec<Chat> = match WatchCoordinator::decode(value) {
                    Ok(parsed) => parsed,
                    Err(err) => {
                        tracing::warn!(error = %err, "dropping malformed chats frame");
                        continue;
                    }
                };
                let alive = this.update(cx, |state, cx| {
                    if state.apply_chats(parsed) {
                        // A first send selects its chat before createChat. Its
                        // task watch deferred until this first registry row;
                        // later snapshots must not replace a live subscription.
                        state.retarget_task_list_watch(cx);
                    }
                    state.apply_pending_deep_link(cx);
                    state.reconcile_change_request_watches(cx);
                    cx.notify();
                });
                if alive.is_err() {
                    return;
                }
            }
            tracing::debug!("chats stream ended; resubscribing");
            if this.update(cx, |_, _| {}).is_err() {
                return;
            }
            cx.background_executor()
                .timer(WatchCoordinator::RETRY_DELAY)
                .await;
        }
    })
}

fn spawn_change_request_watch(
    cx: &mut Context<AppState>,
    handle: EngineHandle,
    target: ChangeRequestWatchKey,
) -> Task<()> {
    cx.spawn(async move |this, cx| {
        loop {
            let params = watch_params(&target);

            let mut subscription = match handle
                .client()
                .subscribe_checked(methods::WATCH_CHECKOUT_CHANGE_REQUEST, params)
                .await
            {
                Ok(subscription) => subscription,
                Err(RpcError::UnknownMethod(_)) => {
                    tracing::debug!(
                        device = %target.device_id,
                        "checkout change requests unsupported on device"
                    );
                    this.update(cx, |state, cx| {
                        state
                            .change_requests
                            .mark_unsupported(target.device_id.clone());
                        cx.notify();
                    })
                    .ok();
                    return;
                }
                Err(err) => {
                    tracing::debug!(
                        device = %target.device_id,
                        cwd = %target.cwd,
                        error = %err,
                        "checkout change request watch unavailable; retrying"
                    );
                    if this.update(cx, |_, _| {}).is_err() {
                        return;
                    }
                    cx.background_executor()
                        .timer(WatchCoordinator::RETRY_DELAY)
                        .await;
                    continue;
                }
            };

            while let Some(value) = subscription.recv().await {
                let snapshot: CheckoutChangeRequestStatus = match WatchCoordinator::decode(value) {
                    Ok(snapshot) => snapshot,
                    Err(err) => {
                        tracing::warn!(
                            device = %target.device_id,
                            cwd = %target.cwd,
                            error = %err,
                            "dropping malformed checkout change request frame"
                        );
                        continue;
                    }
                };
                if this
                    .update(cx, |state, cx| {
                        state.change_requests.store(target.clone(), snapshot);
                        cx.notify();
                    })
                    .is_err()
                {
                    return;
                }
            }

            // Preserve the latest successful snapshot during a transport gap.
            tracing::debug!(
                device = %target.device_id,
                cwd = %target.cwd,
                "checkout change request stream ended; resubscribing"
            );
            if this.update(cx, |_, _| {}).is_err() {
                return;
            }
            cx.background_executor()
                .timer(WatchCoordinator::RETRY_DELAY)
                .await;
        }
    })
}

fn spawn_watch<T: DeserializeOwned + 'static>(
    cx: &mut Context<AppState>,
    handle: EngineHandle,
    method: &'static str,
    apply: fn(&mut AppState, T),
) -> Task<()> {
    cx.spawn(async move |this, cx| {
        // Resubscribe loop: these are the standing Sessions/Spaces
        // watches — a daemon restart ended the stream and a bare return froze
        // them for the rest of the app's life (Working dots staled out
        // to nothing after 45s, and Idle/Completed transitions never arrived
        // again — "the session never completes").
        loop {
            let mut rx = match handle
                .client()
                .subscribe(method, serde_json::json!({}))
                .await
            {
                Ok(rx) => rx,
                Err(err) => {
                    tracing::debug!(method, error = %err, "watch unavailable; retrying");
                    if this.update(cx, |_, _| {}).is_err() {
                        return;
                    }
                    cx.background_executor()
                        .timer(WatchCoordinator::RETRY_DELAY)
                        .await;
                    continue;
                }
            };
            while let Some(value) = rx.recv().await {
                let parsed: T = match WatchCoordinator::decode(value) {
                    Ok(parsed) => parsed,
                    Err(err) => {
                        tracing::warn!(method, error = %err, "dropping malformed watch frame");
                        continue;
                    }
                };
                let alive = this.update(cx, |state, cx| {
                    apply(state, parsed);
                    state.apply_pending_deep_link(cx);
                    if method == methods::WATCH_SPACES {
                        state.reconcile_change_request_watches(cx);
                    }
                    if method == methods::WATCH_BACKGROUND_PROCESSES {
                        state.remove_exited_background_processes(cx);
                    }
                    cx.notify();
                });
                if alive.is_err() {
                    return;
                }
            }
            tracing::debug!(method, "watch stream ended; resubscribing");
            if this.update(cx, |_, _| {}).is_err() {
                return;
            }
            cx.background_executor()
                .timer(WatchCoordinator::RETRY_DELAY)
                .await;
        }
    })
}

fn spawn_message_queue_watch(
    cx: &mut Context<AppState>,
    handle: EngineHandle,
    chat_id: String,
) -> Task<()> {
    cx.spawn(async move |this, cx| {
        loop {
            if let Ok(mut rx) = handle
                .client()
                .subscribe(
                    methods::WATCH_MESSAGE_QUEUE,
                    serde_json::json!({"chatId": chat_id}),
                )
                .await
            {
                while let Some(value) = rx.recv().await {
                    let Ok(queue) = WatchCoordinator::decode::<holt_proto::MessageQueue>(value)
                    else {
                        break;
                    };
                    if this
                        .update(cx, |state, cx| {
                            if state.selected_chat.as_deref() == Some(&chat_id) {
                                state.message_queue = Some(queue);
                                cx.notify();
                            }
                        })
                        .is_err()
                    {
                        return;
                    }
                }
            }
            if this
                .update(cx, |state, cx| {
                    if state.selected_chat.as_deref() == Some(&chat_id) {
                        state.message_queue = None;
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
        }
    })
}

fn spawn_turn_change_set_watch(
    cx: &mut Context<AppState>,
    handle: EngineHandle,
    chat_id: String,
) -> Task<()> {
    cx.spawn(async move |this, cx| {
        loop {
            if let Ok(mut rx) = handle
                .client()
                .subscribe(
                    methods::WATCH_TURN_CHANGE_SET,
                    serde_json::json!({"chatId": chat_id}),
                )
                .await
            {
                while let Some(value) = rx.recv().await {
                    let reply =
                        match WatchCoordinator::decode::<holt_proto::TurnChangeSetReply>(value) {
                            Ok(reply) => reply,
                            Err(err) => {
                                tracing::warn!(error = %err, "dropping malformed change-set frame");
                                continue;
                            }
                        };
                    // `Unsupported` — a non-Git workspace — is not a change
                    // set: no card, never an empty stand-in.
                    let holt_proto::TurnChangeSetReply::Captured(change_set) = reply else {
                        continue;
                    };
                    if this
                        .update(cx, |state, cx| {
                            if state.selected_chat.as_deref() == Some(&chat_id) {
                                state.apply_turn_change_set(change_set);
                                cx.notify();
                            }
                        })
                        .is_err()
                    {
                        return;
                    }
                }
            }
            // The stream ends on a non-Git root (after its one `unsupported`
            // frame) or an engine drop. Unlike the queue watch nothing clears
            // here: the stored sets are settled history, and the next
            // subscription's opening frame refreshes the live one.
            if this.update(cx, |_, _| {}).is_err() {
                return;
            }
            cx.background_executor()
                .timer(WatchCoordinator::RETRY_DELAY)
                .await;
        }
    })
}

fn spawn_transcript_watch(
    cx: &mut Context<AppState>,
    handle: EngineHandle,
    chat_id: String,
    generation: u64,
) -> Task<()> {
    cx.spawn(async move |this, cx| {
        // Outer loop: a delta desync (missed frame) resubscribes immediately
        // and the fresh stream's opening reset heals the copy; a subscribe
        // failure, malformed frame, or stream end retries on a delay. Every
        // path re-enters the loop — a return here freezes the transcript
        // with no banner and no heal short of an app restart (this watch and
        // its engine-side room are the ONLY transcript delivery path). The
        // task itself is dropped by select_chat/apply_chats when the chat is
        // deselected or deleted, so retrying can't outlive relevance.
        'resubscribe: loop {
            let params = serde_json::json!({ "chatId": chat_id });
            let mut rx = match handle
                .client()
                .subscribe(methods::WATCH_DOC_MESSAGES, params)
                .await
            {
                Ok(rx) => rx,
                Err(err) => {
                    tracing::warn!(%chat_id, error = %err, "transcript watch failed; retrying");
                    if this.update(cx, |_, _| {}).is_err() {
                        return;
                    }
                    cx.background_executor()
                        .timer(WatchCoordinator::RETRY_DELAY)
                        .await;
                    continue 'resubscribe;
                }
            };
            while let Some(value) = rx.recv().await {
                let frame: TranscriptFrame = match WatchCoordinator::decode(value) {
                    Ok(frame) => frame,
                    Err(err) => {
                        // Schema skew (a newer peer's entry shape arriving
                        // through sync): a skipped frame is a silently stale
                        // copy, so resubscribe for a fresh reset — delayed,
                        // in case the reset itself is what can't parse.
                        tracing::warn!(error = %err, "malformed transcript frame; resubscribing");
                        cx.background_executor()
                            .timer(WatchCoordinator::RETRY_DELAY)
                            .await;
                        continue 'resubscribe;
                    }
                };
                let is_reset = matches!(&frame, TranscriptFrame::Reset { .. });
                let mut desync = false;
                let mut stale = false;
                let alive = this.update(cx, |state, cx| {
                    // Guard against a stale pump racing a newer selection.
                    // A chat id match is insufficient after A -> B -> A.
                    if state.transcript_watch_generation != generation {
                        stale = true;
                    } else if state.selected_chat.as_deref() == Some(chat_id.as_str()) {
                        if let Err(err) = state.apply_transcript_frame(frame) {
                            tracing::warn!(%chat_id, error = %err, "resubscribing transcript");
                            desync = true;
                        }
                        if is_reset {
                            // The replayed transcript names the Turns whose
                            // persisted cards must come back (ADR-turn-change-sets-and-review).
                            state.restore_turn_change_sets(cx);
                        }
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    return;
                }
                if stale {
                    return;
                }
                if desync {
                    continue 'resubscribe;
                }
            }
            // Stream ended: engine restart, RPC drop, or chat purge. Retry;
            // the purge case is cleaned up by apply_chats dropping this task.
            tracing::debug!(%chat_id, "transcript stream ended; resubscribing");
            if this.update(cx, |_, _| {}).is_err() {
                return;
            }
            cx.background_executor()
                .timer(WatchCoordinator::RETRY_DELAY)
                .await;
        }
    })
}

/// [`spawn_transcript_watch`]'s shape, writing into `sub_transcripts[doc_id]`
/// instead of the selected chat's transcript. The apply guard is PER KEY:
/// the map still holding the key (unwatch/snapshot both remove it), never
/// `selected_chat` — a subagent tab outlives chat switches.
fn spawn_subagent_watch(
    cx: &mut Context<AppState>,
    handle: EngineHandle,
    doc_id: String,
) -> Task<()> {
    cx.spawn(async move |this, cx| {
        'resubscribe: loop {
            let params = serde_json::json!({ "chatId": doc_id });
            let mut rx = match handle
                .client()
                .subscribe(methods::WATCH_DOC_MESSAGES, params)
                .await
            {
                Ok(rx) => rx,
                Err(err) => {
                    tracing::warn!(%doc_id, error = %err, "subagent watch failed; retrying");
                    if this.update(cx, |_, _| {}).is_err() {
                        return;
                    }
                    cx.background_executor()
                        .timer(WatchCoordinator::RETRY_DELAY)
                        .await;
                    continue 'resubscribe;
                }
            };
            while let Some(value) = rx.recv().await {
                let frame: TranscriptFrame = match WatchCoordinator::decode(value) {
                    Ok(frame) => frame,
                    Err(err) => {
                        tracing::warn!(error = %err, "malformed subagent frame; resubscribing");
                        cx.background_executor()
                            .timer(WatchCoordinator::RETRY_DELAY)
                            .await;
                        continue 'resubscribe;
                    }
                };
                let mut desync = false;
                let alive = this.update(cx, |state, cx| {
                    // A stale pump racing a snapshot/unwatch finds no key.
                    if let Some(rows) = state.sub_transcripts.get_mut(&doc_id) {
                        if let Err(err) = holt_doc::apply_transcript_frame(rows, frame) {
                            tracing::warn!(%doc_id, error = %err, "resubscribing subagent watch");
                            desync = true;
                        }
                        state.sub_retries.remove(&doc_id);
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    return;
                }
                if desync {
                    continue 'resubscribe;
                }
            }
            tracing::debug!(%doc_id, "subagent stream ended; resubscribing");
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
    use chrono::TimeDelta;
    // `SessionStatus` is only needed to build the fixtures below — the module
    // itself derives everything through `holt_proto::view`.
    use holt_proto::{SessionStatus, UserProfile};

    #[tokio::test]
    async fn bootstrap_embeds_the_local_engine() {
        let dir = tempfile::tempdir().unwrap();
        let handle = EngineHandle::bootstrap(EngineBootConfig {
            data_dir: dir.path().to_path_buf(),
        })
        .await
        .unwrap();
        assert_eq!(handle.mode(), EngineMode::InProcess);
        assert_eq!(handle.engine_info().workspace_scope, WorkspaceScope::Local);
        let ready = handle
            .client()
            .call(methods::ENGINE_READY, serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(ready, serde_json::json!({ "ready": true }));
        let providers = handle
            .client()
            .call(methods::LIST_PROVIDERS, serde_json::json!({}))
            .await
            .unwrap();
        assert!(
            providers
                .as_array()
                .is_some_and(|providers| !providers.is_empty())
        );
        assert!(matches!(
            handle
                .client()
                .call(methods::QUEUE_COMMAND, serde_json::json!({}))
                .await,
            Err(RpcError::Failed(_))
        ));
    }

    fn chat(id: &str, created_min: i64, last_msg_min: Option<i64>) -> Chat {
        let base = DateTime::parse_from_rfc3339("2026-07-19T12:00:00Z")
            .unwrap()
            .to_utc();
        Chat {
            id: id.into(),
            device_id: "dev".into(),
            title: None,
            title_source: Default::default(),
            title_task_started: false,
            archived: false,
            pinned: false,
            cwd: None,
            branch: None,
            checkout_id: None,
            source_context: None,
            config: None,
            last_message_preview: None,
            last_message_at: last_msg_min.map(|m| base + TimeDelta::minutes(m)),
            created_at: base + TimeDelta::minutes(created_min),
            space_id: None,
            last_seen_at: None,
            room_gen: None,
            compact_before_next_turn: false,
            plan_mode: None,
            worktree: None,
            provider_mode: false,
            routine_run: None,
            goal: None,
        }
    }

    fn space(id: &str, device_id: &str, path: &str, created_min: i64) -> Space {
        let base = DateTime::parse_from_rfc3339("2026-07-19T12:00:00Z")
            .unwrap()
            .to_utc();
        Space {
            id: id.into(),
            device_id: device_id.into(),
            path: path.into(),
            name: None,
            git_detected: false,
            git_checked_at: None,
            checkout_id: None,
            created_at: base + TimeDelta::minutes(created_min),
        }
    }

    fn chat_row(id: &str, cwd: Option<&str>, space_id: Option<&str>) -> Chat {
        use holt_proto::TitleSource;
        Chat {
            id: id.into(),
            device_id: "dev".into(),
            title: None,
            title_source: TitleSource::Automatic,
            title_task_started: false,
            archived: false,
            pinned: false,
            cwd: cwd.map(str::to_string),
            branch: None,
            checkout_id: None,
            source_context: None,
            config: None,
            last_message_preview: None,
            last_message_at: None,
            created_at: Utc::now(),
            space_id: space_id.map(str::to_string),
            last_seen_at: None,
            room_gen: None,
            compact_before_next_turn: false,
            plan_mode: None,
            worktree: None,
            provider_mode: false,
            routine_run: None,
            goal: None,
        }
    }

    /// A workspace search's selector and join root always describe ONE
    /// owner (ticket 09): a chat with a cwd owns both; a cwd-less chat
    /// falls back to ITS OWN space's path (the engine's resolution order —
    /// never a mismatched selected space); before a chat exists the space
    /// owns both.
    #[test]
    fn search_selector_and_root_describe_one_owner() {
        let mut s = AppState::new();
        s.spaces = vec![
            space("space-1", "dev", "/tmp/space-1", 0),
            space("space-2", "dev", "/tmp/space-2", 10),
        ];

        // A chat with its own cwd.
        s.chats = vec![chat_row("chat-1", Some("/tmp/elsewhere"), Some("space-1"))];
        s.selected_chat = Some("chat-1".into());
        s.selected_space = Some("space-2".into());
        assert_eq!(
            s.search_selector(),
            Some(SearchSelector::Chat("chat-1".into()))
        );
        assert_eq!(s.search_root(), Some(PathBuf::from("/tmp/elsewhere")));

        // A cwd-less chat roots at ITS OWN space, not the selected one.
        s.chats = vec![chat_row("chat-2", None, Some("space-1"))];
        s.selected_chat = Some("chat-2".into());
        assert_eq!(
            s.search_selector(),
            Some(SearchSelector::Chat("chat-2".into()))
        );
        assert_eq!(s.search_root(), Some(PathBuf::from("/tmp/space-1")));

        // Before a chat exists, the space owns both.
        s.selected_chat = None;
        s.selected_space = Some("space-2".into());
        assert_eq!(
            s.search_selector(),
            Some(SearchSelector::Space("space-2".into()))
        );
        assert_eq!(s.search_root(), Some(PathBuf::from("/tmp/space-2")));
    }

    fn session(
        chat_id: &str,
        status: SessionStatus,
        updated_secs_ago: i64,
        now: DateTime<Utc>,
    ) -> Session {
        Session {
            chat_id: chat_id.into(),
            device_id: "dev".into(),
            status,
            started_at: None,
            updated_at: now - TimeDelta::seconds(updated_secs_ago),
        }
    }

    fn user_entry(id: &str) -> SessionMessageEntry {
        SessionMessageEntry {
            id: id.into(),
            role: holt_doc::MessageRole::User,
            parts: Vec::new(),
            created_at: 0,
            device_id: "dev".into(),
            status: None,
            continuation_of: None,
        }
    }

    fn turn_change_set(
        message_id: &str,
        phase: holt_proto::TurnChangeSetPhase,
        files: Vec<holt_proto::TurnFileChange>,
    ) -> holt_proto::TurnChangeSet {
        holt_proto::TurnChangeSet {
            chat_id: "chat-1".into(),
            message_id: message_id.into(),
            phase,
            additions: files.iter().map(|file| file.additions).sum(),
            deletions: files.iter().map(|file| file.deletions).sum(),
            truncated: false,
            updated_at: Utc::now(),
            files,
        }
    }

    fn turn_file(path: &str, additions: u32) -> holt_proto::TurnFileChange {
        holt_proto::TurnFileChange {
            path: path.into(),
            old_path: None,
            status: holt_proto::TurnFileChangeStatus::Modified,
            additions,
            deletions: 0,
            binary: false,
        }
    }

    /// The card store's lifecycle (ADR-turn-change-sets-and-review ticket 03): a live set updates in
    /// place, the final freezes it (nothing moves it afterwards — not even a
    /// stale live frame), an empty set never shows a card, and a final that
    /// emptied out (net zero at settle) retires the live card it replaces.
    #[test]
    fn turn_change_sets_store_live_freeze_and_retire() {
        use holt_proto::TurnChangeSetPhase::{Final, Live};

        let mut s = AppState::new();
        // An empty live set (baseline captured, nothing touched yet): no card.
        s.apply_turn_change_set(turn_change_set("m-1", Live, Vec::new()));
        assert!(s.turn_change_sets.is_empty());

        // Edits land: the live card shows and keeps updating in place.
        s.apply_turn_change_set(turn_change_set("m-1", Live, vec![turn_file("a.rs", 1)]));
        s.apply_turn_change_set(turn_change_set("m-1", Live, vec![turn_file("a.rs", 2)]));
        assert_eq!(
            s.turn_change_sets["m-1"].files,
            vec![turn_file("a.rs", 2)],
            "a live set is the latest frame"
        );

        // The final freezes; a late frame for the same Turn never moves it.
        s.apply_turn_change_set(turn_change_set("m-1", Final, vec![turn_file("a.rs", 3)]));
        s.apply_turn_change_set(turn_change_set("m-1", Live, vec![turn_file("a.rs", 9)]));
        assert_eq!(
            s.turn_change_sets["m-1"].files,
            vec![turn_file("a.rs", 3)],
            "the frozen final is immutable"
        );
        assert_eq!(s.turn_change_sets["m-1"].phase, Final);

        // A net-zero settle retires the live card, and an empty final over
        // nothing stores nothing.
        s.apply_turn_change_set(turn_change_set("m-2", Live, vec![turn_file("b.rs", 1)]));
        s.apply_turn_change_set(turn_change_set("m-2", Final, Vec::new()));
        assert!(!s.turn_change_sets.contains_key("m-2"));
        s.apply_turn_change_set(turn_change_set("m-3", Final, Vec::new()));
        assert!(!s.turn_change_sets.contains_key("m-3"));

        // A prune retracts its Turn: the engine's empty retraction retires
        // even a frozen final, and any later Turn's frames — live or final —
        // land under the same message id.
        s.apply_turn_change_set(turn_change_set("m-4", Final, vec![turn_file("c.rs", 5)]));
        s.apply_turn_change_set(turn_change_set("m-4", Final, Vec::new()));
        assert!(!s.turn_change_sets.contains_key("m-4"));
        s.apply_turn_change_set(turn_change_set("m-4", Live, vec![turn_file("d.rs", 2)]));
        assert_eq!(s.turn_change_sets["m-4"].files, vec![turn_file("d.rs", 2)]);
        s.apply_turn_change_set(turn_change_set("m-4", Final, vec![turn_file("d.rs", 3)]));
        assert_eq!(s.turn_change_sets["m-4"].files, vec![turn_file("d.rs", 3)]);
    }

    #[test]
    fn upload_progress_percent_clamps_and_clears() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};
        let mut s = AppState::new();
        assert_eq!(s.upload_progress_percent(), None);

        let done = Arc::new(AtomicU64::new(0));
        s.begin_upload_progress(1_000, done.clone());
        assert_eq!(s.upload_progress_percent(), Some(0));
        done.store(430, Ordering::Relaxed);
        assert_eq!(s.upload_progress_percent(), Some(43));
        // The last point belongs to commit+queue — never show a stuck 100%.
        done.store(1_000, Ordering::Relaxed);
        assert_eq!(s.upload_progress_percent(), Some(99));
        // Overshoot (b64 padding rounding) stays clamped.
        done.store(1_002, Ordering::Relaxed);
        assert_eq!(s.upload_progress_percent(), Some(99));

        s.end_upload_progress();
        assert_eq!(s.upload_progress_percent(), None);

        // A zero-byte total renders as plain "Sending…", not a percent.
        s.begin_upload_progress(0, Arc::new(AtomicU64::new(0)));
        assert_eq!(s.upload_progress_percent(), None);
    }

    #[test]
    fn send_pending_overlays_working_until_the_grace_window() {
        let now = Utc::now();
        let s_chat = chat("c", 0, Some(10)); // unseen, no session row
        let mut s = AppState::new();
        assert_eq!(s.display_status_for(&s_chat, now), ChatIndicator::Completed);
        assert_eq!(s.indicator_for("c", now), Indicator::None);
        s.begin_pending_send("c", "m1", now);
        assert_eq!(s.display_status_for(&s_chat, now), ChatIndicator::Working);
        assert_eq!(s.indicator_for("c", now), Indicator::Working);
        // Time-bounded: an offline host must not leave an eternal spinner —
        // past the grace the overlay yields (and `send_undelivered` takes
        // over with the explicit failed state).
        let later = now + TimeDelta::milliseconds(UNDELIVERED_GRACE_MS + 1);
        assert_eq!(
            s.display_status_for(&s_chat, later),
            ChatIndicator::Completed
        );
        assert_eq!(s.indicator_for("c", later), Indicator::None);
        assert!(s.send_undelivered("c", later));
    }

    #[test]
    fn send_pending_acked_when_the_host_writes_the_message_back() {
        let now = Utc::now();
        let mut s = AppState::new();
        s.selected_chat = Some("c".into());
        s.begin_pending_send("c", "m1", now);
        // A frame without the message keeps the overlay.
        s.apply_transcript(vec![user_entry("other")]);
        assert!(s.send_pending("c", now));
        // The host executed the command: our id comes back in the doc.
        s.apply_transcript(vec![user_entry("other"), user_entry("m1")]);
        assert!(!s.send_pending("c", now));
    }

    #[test]
    fn send_failure_cleanup_only_ends_its_own_overlay() {
        let now = Utc::now();
        let mut s = AppState::new();
        s.begin_pending_send("c", "m1", now);
        s.begin_pending_send("c", "m2", now); // quick resend superseded m1
        s.end_pending_send("c", "m1"); // m1's failure cleanup arrives late
        assert!(s.send_pending("c", now), "m2's overlay must survive");
        s.end_pending_send("c", "m2");
        assert!(!s.send_pending("c", now));
    }

    #[test]
    fn chats_sort_by_last_message_desc_with_created_fallback() {
        let mut chats = vec![
            chat("a", 0, Some(10)),
            chat("b", 5, None), // no messages → keys on created_at (+5min)
            chat("c", 1, Some(30)),
            chat("d", 40, None), // created after every message
        ];
        sort_chats(&mut chats);
        let order: Vec<&str> = chats.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(order, ["d", "c", "a", "b"]);
    }

    #[test]
    fn chat_sort_ties_are_deterministic() {
        let mut chats = vec![chat("z", 0, Some(10)), chat("a", 0, Some(10))];
        sort_chats(&mut chats);
        assert_eq!(chats[0].id, "a");
    }

    #[test]
    fn working_indicator_staleness() {
        let now = Utc::now();
        // Fresh working session shows.
        let fresh = session("c", SessionStatus::Working, 10, now);
        assert_eq!(effective_indicator(Some(&fresh), now), Indicator::Working);
        // Stale working session is suppressed — crashed backend, not eternal spinner.
        let stale = session("c", SessionStatus::Working, 46, now);
        assert_eq!(effective_indicator(Some(&stale), now), Indicator::None);
        // Exactly at the boundary still shows (strictly-older-than semantics).
        let edge = session("c", SessionStatus::Working, 45, now);
        assert_eq!(effective_indicator(Some(&edge), now), Indicator::Working);
        // Future timestamps (clock skew) count as fresh.
        let skewed = session("c", SessionStatus::Working, -30, now);
        assert_eq!(effective_indicator(Some(&skewed), now), Indicator::Working);
    }

    #[test]
    fn indicator_kinds() {
        let now = Utc::now();
        assert_eq!(effective_indicator(None, now), Indicator::None);
        let idle = session("c", SessionStatus::Idle, 0, now);
        assert_eq!(effective_indicator(Some(&idle), now), Indicator::None);
        // Errored is not staleness-gated: the error stays visible.
        let errored = session("c", SessionStatus::Errored, 600, now);
        assert_eq!(effective_indicator(Some(&errored), now), Indicator::Errored);
        let awaiting = session("c", SessionStatus::AwaitingInput, 5, now);
        assert_eq!(
            effective_indicator(Some(&awaiting), now),
            Indicator::AwaitingInput
        );
        let awaiting_stale = session("c", SessionStatus::AwaitingInput, 300, now);
        assert_eq!(
            effective_indicator(Some(&awaiting_stale), now),
            Indicator::None
        );
    }

    #[test]
    fn display_status_derivation() {
        let now = Utc::now();
        let mut c = chat("c", 0, Some(10));
        // Live states win regardless of seen.
        let working = session("c", SessionStatus::Working, 5, now);
        assert_eq!(
            display_status(&c, Some(&working), now),
            ChatIndicator::Working
        );
        let awaiting = session("c", SessionStatus::AwaitingInput, 5, now);
        assert_eq!(
            display_status(&c, Some(&awaiting), now),
            ChatIndicator::AwaitingInput
        );
        // Finished + unseen = Completed (no session row at all).
        assert_eq!(display_status(&c, None, now), ChatIndicator::Completed);
        // Idle session + unseen = Completed.
        let idle = session("c", SessionStatus::Idle, 5, now);
        assert_eq!(
            display_status(&c, Some(&idle), now),
            ChatIndicator::Completed
        );
        // Stale working session falls back to the seen check.
        let stale = session("c", SessionStatus::Working, 300, now);
        assert_eq!(
            display_status(&c, Some(&stale), now),
            ChatIndicator::Completed
        );
        // Seen after the last message = Idle.
        c.last_seen_at = c.last_message_at.map(|t| t + TimeDelta::minutes(1));
        assert_eq!(display_status(&c, Some(&idle), now), ChatIndicator::Idle);
        // Errored + unseen = Errored; seen clears it to Idle.
        let errored = session("c", SessionStatus::Errored, 600, now);
        assert_eq!(display_status(&c, Some(&errored), now), ChatIndicator::Idle);
        c.last_seen_at = None;
        assert_eq!(
            display_status(&c, Some(&errored), now),
            ChatIndicator::Errored
        );
        // No messages at all: nothing to see — Idle.
        let fresh = chat("f", 0, None);
        assert_eq!(display_status(&fresh, None, now), ChatIndicator::Idle);
    }

    #[test]
    fn active_list_sorts_by_recency_only_status_never_moves_rows() {
        let a = chat("a", 0, Some(10)); // Completed (older)
        let b = chat("b", 0, Some(20)); // Completed (newer)
        let c = chat("c", 0, Some(5)); // AwaitingInput
        let d = chat("d", 0, Some(1)); // Working
        let mut rows = vec![
            (ChatIndicator::Completed, &a),
            (ChatIndicator::Completed, &b),
            (ChatIndicator::AwaitingInput, &c),
            (ChatIndicator::Working, &d),
        ];
        sort_active(&mut rows);
        let order: Vec<&str> = rows.iter().map(|(_, c)| c.id.as_str()).collect();
        assert_eq!(order, ["b", "a", "c", "d"], "recency desc, status ignored");

        // Opening a completed session (completed → seen → idle) must NOT
        // change its position (user report: rows jumped under the pointer).
        let mut seen = vec![
            (ChatIndicator::Idle, &a),
            (ChatIndicator::Completed, &b),
            (ChatIndicator::AwaitingInput, &c),
            (ChatIndicator::Working, &d),
        ];
        sort_active(&mut seen);
        let order_after: Vec<&str> = seen.iter().map(|(_, c)| c.id.as_str()).collect();
        assert_eq!(order, order_after);
    }

    #[test]
    fn tabs_order_by_creation_not_activity() {
        let a = chat("a", 5, Some(100)); // created later, very active
        let b = chat("b", 1, Some(2));
        let mut tabs = vec![&a, &b];
        sort_tabs(&mut tabs);
        let order: Vec<&str> = tabs.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(order, ["b", "a"]);
    }

    #[test]
    fn apply_spaces_sorts_and_heals_selection() {
        let mut state = AppState::new();
        state.apply_spaces(vec![
            space("s2", "dev", "/b", 2),
            space("s1", "dev", "/a", 1),
        ]);
        let ids: Vec<&str> = state.spaces.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["s1", "s2"]);
        // First frame auto-selects the first space.
        assert_eq!(state.selected_space.as_deref(), Some("s1"));
        state.selected_space = Some("s2".into());
        // Vanished selection heals to the first space.
        state.apply_spaces(vec![space("s1", "dev", "/a", 1)]);
        assert_eq!(state.selected_space.as_deref(), Some("s1"));
        // No spaces at all: selection clears.
        state.apply_spaces(vec![]);
        assert_eq!(state.selected_space, None);
    }

    /// `/init` availability reads the send target's space (ADR-home-space-for-project-less-chats): the
    /// selected chat's, else the canvas pick. Home → unavailable.
    #[test]
    fn target_in_home_space_follows_chat_then_canvas() {
        let mut state = AppState::new();
        state.apply_spaces(vec![
            space(HOME_SPACE_ID, "dev", "/home-default", 0),
            space("p1", "dev", "/work/api", 1),
        ]);
        // Canvas on a real project.
        state.selected_space = Some("p1".into());
        assert!(!state.target_in_home_space());
        // Canvas on Home.
        state.selected_space = Some(HOME_SPACE_ID.into());
        assert!(state.target_in_home_space());
        // A selected chat outranks the canvas pick: a Home chat stays Home
        // even while the canvas pick remembers a project.
        let mut c1 = chat("c1", 1, None);
        c1.space_id = Some(HOME_SPACE_ID.into());
        state.chats.push(c1);
        state.selected_chat = Some("c1".into());
        assert!(state.target_in_home_space());
        let mut c2 = chat("c2", 2, None);
        c2.space_id = Some("p1".into());
        state.chats.push(c2);
        state.selected_chat = Some("c2".into());
        assert!(!state.target_in_home_space());
    }

    #[test]
    fn chats_in_space_filters_and_orders() {
        let mut state = AppState::new();
        state.apply_spaces(vec![space("s1", "dev", "/a", 1)]);
        let mut in_space_new = chat("new", 5, None);
        in_space_new.space_id = Some("s1".into());
        let mut in_space_old = chat("old", 1, Some(50)); // active but created first
        in_space_old.space_id = Some("s1".into());
        let mut other = chat("other", 2, None);
        other.space_id = Some("s2".into());
        let mut archived = chat("gone", 0, None);
        archived.space_id = Some("s1".into());
        archived.archived = true;
        let dangling = chat("dangling", 3, None); // no space id
        state.apply_chats(vec![in_space_new, in_space_old, other, archived, dangling]);
        let ids: Vec<&str> = state
            .chats_in_space("s1")
            .iter()
            .map(|c| c.id.as_str())
            .collect();
        assert_eq!(ids, ["old", "new"]);
        // The overview shows every live-space chat (idle included); chats
        // of unknown or missing spaces stay hidden (ADR-home-space-for-project-less-chats made a missing
        // space unreachable). Completed ("old") outranks idle ("new").
        let now = Utc::now();
        let overview: Vec<&str> = state
            .overview_chats(now)
            .iter()
            .map(|(_, c)| c.id.as_str())
            .collect();
        assert_eq!(overview, ["old", "new"]);
    }

    #[test]
    fn apply_chats_follows_a_space_migration_not_the_space_value() {
        let mut state = AppState::new();
        let mut a = chat("a", 0, None);
        a.space_id = Some("s1".into());
        state.apply_chats(vec![a.clone()]);
        state.selected_chat = Some("a".into());
        state.selected_space = Some("s1".into());
        // The session-worktree migration re-parents the chat: the project
        // pick follows the change.
        let mut migrated = a.clone();
        migrated.space_id = Some("wt-a".into());
        state.apply_chats(vec![migrated.clone()]);
        assert_eq!(state.selected_space.as_deref(), Some("wt-a"));
        // An ordinary frame with an unchanged space_id never moves the pick —
        // the user may have chosen another project meanwhile.
        state.selected_space = Some("s2".into());
        let unchanged = migrated.clone();
        state.apply_chats(vec![unchanged]);
        assert_eq!(state.selected_space.as_deref(), Some("s2"));
        // A second migration follows again.
        let mut moved_again = migrated;
        moved_again.space_id = Some("s3".into());
        state.apply_chats(vec![moved_again]);
        assert_eq!(state.selected_space.as_deref(), Some("s3"));
    }

    #[test]
    fn apply_chats_drops_vanished_selection() {
        let mut state = AppState::new();
        state.apply_chats(vec![chat("a", 0, None), chat("b", 1, None)]);
        state.selected_chat = Some("a".into());
        state.transcript = vec![];
        state.apply_chats(vec![chat("b", 1, None)]);
        assert_eq!(state.selected_chat, None);
        // Still-present selection survives.
        state.selected_chat = Some("b".into());
        state.apply_chats(vec![chat("b", 1, None), chat("c", 2, None)]);
        assert_eq!(state.selected_chat.as_deref(), Some("b"));
        // Archiving the selected chat drops it too — archived threads are
        // not viewable anywhere, same as a deleted one.
        let mut archived_b = chat("b", 1, None);
        archived_b.archived = true;
        state.apply_chats(vec![archived_b, chat("c", 2, None)]);
        assert_eq!(state.selected_chat, None);
    }

    #[test]
    fn apply_chat_config_stamps_the_row() {
        let mut state = AppState::new();
        state.apply_chats(vec![chat("a", 0, None), chat("b", 1, None)]);
        let config = holt_proto::ChatConfig {
            provider: holt_proto::ProviderId("anthropic".into()),
            model: "claude-fable-5".into(),
            reasoning: Some(holt_proto::ReasoningLevel::XHigh),
            model_options: serde_json::Map::new(),
            permission_mode: holt_proto::PermissionMode::default(),
            scope: Default::default(),
        };
        state.apply_chat_config("a", config.clone());
        assert_eq!(
            state.chats.iter().find(|c| c.id == "a").unwrap().config,
            Some(config)
        );
        assert!(
            state
                .chats
                .iter()
                .find(|c| c.id == "b")
                .unwrap()
                .config
                .is_none()
        );
        // Unknown chat: no-op, no panic.
        state.apply_chat_config(
            "missing",
            holt_proto::ChatConfig {
                provider: holt_proto::ProviderId("anthropic".into()),
                model: "openai/gpt-5.4".into(),
                reasoning: None,
                model_options: serde_json::Map::new(),
                permission_mode: holt_proto::PermissionMode::default(),
                scope: Default::default(),
            },
        );
    }

    #[test]
    fn visible_chats_filters_archived() {
        let mut state = AppState::new();
        let mut archived = chat("a", 0, Some(99));
        archived.archived = true;
        state.apply_chats(vec![archived, chat("b", 1, None)]);
        let visible: Vec<&str> = state.visible_chats().map(|c| c.id.as_str()).collect();
        assert_eq!(visible, ["b"]);
    }

    #[test]
    fn jump_slots_count_the_rows_the_sidebar_draws() {
        let now = Utc::now();
        let mut state = AppState::new();
        let mut in_space = chat("a", 0, Some(3));
        in_space.space_id = Some("s1".into());
        let mut other_space = chat("b", 1, Some(2));
        other_space.space_id = Some("s2".into());
        let mut archived = chat("gone", 2, Some(1));
        archived.space_id = Some("s1".into());
        archived.archived = true;
        state.apply_spaces(vec![
            space("s1", "d1", "/tmp/s1", 0),
            space("s2", "d1", "/tmp/s2", 1),
        ]);
        state.apply_chats(vec![in_space, other_space, archived]);

        // The archived row is not in the active list, so no slot reaches it.
        let order: Vec<&str> = state
            .sidebar_chats(now, None)
            .iter()
            .map(|(_, c)| c.id.as_str())
            .collect();
        assert_eq!(order.len(), 2);
        assert!(!order.contains(&"gone"));

        // A project filter renumbers: the visible rows only.
        let filtered: Vec<&str> = state
            .sidebar_chats(now, Some("s2"))
            .iter()
            .map(|(_, c)| c.id.as_str())
            .collect();
        assert_eq!(filtered, ["b"]);
    }

    #[test]
    fn archive_shortcut_only_targets_an_open_active_chat() {
        let mut state = AppState::new();
        let mut archived = chat("a", 0, None);
        archived.archived = true;
        state.apply_chats(vec![archived, chat("b", 1, None)]);
        // No chat open: nothing to archive.
        assert_eq!(state.archivable_selected_chat(), None);
        // The open active chat is the target.
        state.selected_chat = Some("b".into());
        assert_eq!(state.archivable_selected_chat(), Some("b"));
        // An already archived chat stays put — the shortcut never unarchives.
        state.selected_chat = Some("a".into());
        assert_eq!(state.archivable_selected_chat(), None);
    }

    #[test]
    fn echoes_show_until_doc_frame_confirms() {
        let mut state = AppState::new();
        state.selected_chat = Some("c1".into());
        let echo = SessionMessageEntry {
            id: "m1".into(),
            role: holt_doc::MessageRole::User,
            parts: vec![],
            created_at: 0,
            device_id: "local".into(),
            status: None,
            continuation_of: None,
        };
        state.push_echo("c1", echo.clone());
        // Duplicate pushes dedupe.
        state.push_echo("c1", echo.clone());
        assert_eq!(state.pending_echoes().len(), 1);
        // Frames without the id keep the echo.
        state.apply_transcript(vec![]);
        assert_eq!(state.pending_echoes().len(), 1);
        // The confirming frame prunes it.
        state.apply_transcript(vec![SessionMessageEntry {
            id: "m1".into(),
            ..echo.clone()
        }]);
        assert!(state.pending_echoes().is_empty());
        // Failure path: explicit removal.
        state.push_echo(
            "c1",
            SessionMessageEntry {
                id: "m2".into(),
                ..echo.clone()
            },
        );
        state.remove_echo("c1", "m2");
        assert!(state.pending_echoes().is_empty());
        // Echoes are per chat.
        state.push_echo(
            "other",
            SessionMessageEntry {
                id: "m3".into(),
                ..echo
            },
        );
        assert!(state.pending_echoes().is_empty());
    }

    #[test]
    fn transcript_replay_barrier_requires_the_opening_reset() {
        let mut state = AppState::new();
        assert!(!state.transcript_replayed);

        state
            .apply_transcript_frame(TranscriptFrame::Delta {
                upsert: Vec::new(),
                append: Vec::new(),
                remove: Vec::new(),
                count: 0,
            })
            .expect("empty delta");
        assert!(!state.transcript_replayed);

        state
            .apply_transcript_frame(TranscriptFrame::Reset { reset: Vec::new() })
            .expect("empty reset");
        assert!(state.transcript_replayed);
    }

    #[test]
    fn a_ready_connection_is_always_a_ready_gate() {
        for auth in [
            None,
            Some(AuthState::SignedOut),
            Some(AuthState::SignedIn {
                user: UserProfile {
                    id: "u".into(),
                    email: "u@example.com".into(),
                    name: None,
                },
                org_id: None,
            }),
        ] {
            assert_eq!(
                gate_phase(
                    &ConnectionStatus::Ready,
                    Some(WorkspaceScope::Local),
                    auth.as_ref()
                ),
                GatePhase::Ready
            );
        }
    }

    #[test]
    fn auth_changes_do_not_change_a_local_runtime_scope_or_watches() {
        let mut state = AppState::new();
        state.workspace_scope = Some(WorkspaceScope::Local);
        state.watch_tasks.push(Task::ready(()));

        state.apply_auth(AuthState::NeedsOrganization {
            user: UserProfile {
                id: "u".into(),
                email: "w@example.com".into(),
                name: None,
            },
        });
        assert_eq!(state.workspace_scope, Some(WorkspaceScope::Local));
        assert_eq!(state.watch_tasks.len(), 1);

        state.apply_auth(AuthState::SignedIn {
            user: UserProfile {
                id: "u".into(),
                email: "w@example.com".into(),
                name: None,
            },
            org_id: Some("org-1".into()),
        });
        assert_eq!(state.workspace_scope, Some(WorkspaceScope::Local));
        assert_eq!(state.watch_tasks.len(), 1);
    }

    #[test]
    fn auth_frames_parse_both_wire_shapes() {
        // Proto shape.
        let proto = serde_json::json!({ "state": "signedOut" });
        assert_eq!(parse_auth_state(&proto), Some(AuthState::SignedOut));
        // Engine shape (`_tag`, PascalCase, orgId).
        let engine = serde_json::json!({
            "_tag": "SignedIn",
            "user": { "id": "u1", "email": "w@example.com" },
            "orgId": "org-1",
        });
        let Some(AuthState::SignedIn { user, org_id }) = parse_auth_state(&engine) else {
            panic!("expected SignedIn");
        };
        assert_eq!(user.email, "w@example.com");
        assert_eq!(org_id.as_deref(), Some("org-1"));
        let needs = serde_json::json!({
            "_tag": "NeedsOrganization",
            "user": { "id": "u1", "email": "w@example.com", "name": "W" },
        });
        assert!(matches!(
            parse_auth_state(&needs),
            Some(AuthState::NeedsOrganization { .. })
        ));
        // Garbage → None (frame dropped, not a crash).
        assert_eq!(
            parse_auth_state(&serde_json::json!({ "_tag": "Wat" })),
            None
        );
        assert_eq!(parse_auth_state(&serde_json::json!(42)), None);
    }

    fn chat_with_cwd(id: &str, created_min: i64, cwd: Option<&str>) -> Chat {
        let mut c = chat(id, created_min, None);
        c.cwd = cwd.map(str::to_string);
        c
    }

    #[test]
    fn project_labels_from_cwd() {
        assert_eq!(project_label(Some("/home/w/dev/holt")), "holt");
        assert_eq!(project_label(Some("/home/w/dev/holt/")), "holt");
        assert_eq!(project_label(None), "No project");
        assert_eq!(project_label(Some("   ")), "No project");
        assert_eq!(project_label(Some("/")), "/");
    }

    #[test]
    fn grouped_sidebar_preserves_recency_order() {
        // Input is sidebar-sorted (most recent first).
        let chats = [
            chat_with_cwd("a", 9, Some("/dev/holt")),
            chat_with_cwd("b", 8, Some("/dev/zed")),
            chat_with_cwd("c", 7, Some("/dev/holt")),
            chat_with_cwd("d", 6, None),
        ];
        let groups = group_chats(chats.iter());
        let labels: Vec<&str> = groups.iter().map(|g| g.label.as_str()).collect();
        // Groups ordered by their most recent chat; rows keep order.
        assert_eq!(labels, ["holt", "zed", "No project"]);
        let holt_ids: Vec<&str> = groups[0].chats.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(holt_ids, ["a", "c"]);
        assert!(group_chats(std::iter::empty()).is_empty());
    }

    #[test]
    fn relative_times_match_holt_format() {
        let now = Utc::now();
        let ago = |secs: i64| now - chrono::Duration::seconds(secs);
        assert_eq!(format_time_ago(ago(0), now), "now");
        assert_eq!(format_time_ago(ago(59), now), "now");
        assert_eq!(format_time_ago(ago(60), now), "1m");
        assert_eq!(format_time_ago(ago(59 * 60), now), "59m");
        assert_eq!(format_time_ago(ago(60 * 60), now), "1h");
        assert_eq!(format_time_ago(ago(23 * 3600 + 3599), now), "23h");
        assert_eq!(format_time_ago(ago(24 * 3600), now), "1d");
        assert_eq!(format_time_ago(ago(6 * 86400), now), "6d");
        assert_eq!(format_time_ago(ago(7 * 86400), now), "1w");
        assert_eq!(format_time_ago(ago(30 * 86400), now), "4w");
        assert_eq!(format_time_ago(ago(35 * 86400), now), "1mo");
        assert_eq!(format_time_ago(ago(400 * 86400), now), "1y");
        // Clock skew (future timestamps) clamps to "now".
        assert_eq!(
            format_time_ago(now + chrono::Duration::hours(2), now),
            "now"
        );
    }

    #[test]
    fn chat_location_joins_project_and_branch() {
        let mut c = chat_with_cwd("x", 1, Some("/home/w/dev/soccertcg"));
        c.branch = Some("holt/rebalance".into());
        assert_eq!(
            chat_location(&c).as_deref(),
            Some("soccertcg · holt/rebalance")
        );
        c.branch = None;
        assert_eq!(chat_location(&c).as_deref(), Some("soccertcg"));
        c.cwd = None;
        c.branch = Some("main".into());
        assert_eq!(chat_location(&c).as_deref(), Some("main"));
        c.branch = Some("   ".into());
        assert_eq!(chat_location(&c), None);
        c.branch = None;
        assert_eq!(chat_location(&c), None);
    }

    #[test]
    fn delivery_degradation_and_queued_sends_tell_the_truth() {
        use holt_proto::{ChatConnectivity, ConnectivityState};
        let now = Utc::now();
        let mut s = AppState {
            local_device_id: Some("local".into()),
            ..Default::default()
        };
        let mut remote = chat("c-remote", 0, None);
        remote.device_id = "remote".into();
        let mut local = chat("c-local", 0, None);
        local.device_id = "local".into();
        s.chats = vec![remote, local];
        s.connectivity.state = ConnectivityState::Connected;
        s.connectivity.chats = vec![ChatConnectivity {
            chat_id: "c-remote".into(),
            connected: true,
            pending_pushes: 0,
        }];

        // Healthy: nothing degraded.
        assert!(!s.chat_delivery_degraded("c-remote"));
        assert!(!s.chat_delivery_degraded("c-local"));

        // The chat's own room down → degraded even while globally Connected.
        s.connectivity.chats[0].connected = false;
        assert!(s.chat_delivery_degraded("c-remote"));
        s.connectivity.chats[0].connected = true;

        // OS offline: a non-local chat degrades; a locally-hosted chat NEVER
        // does (the queued command executes on this device even fully
        // offline).
        s.connectivity.state = ConnectivityState::Offline;
        assert!(s.chat_delivery_degraded("c-remote"));
        assert!(!s.chat_delivery_degraded("c-local"));

        // Local profile (Disabled): nothing degrades.
        s.connectivity.state = ConnectivityState::Disabled;
        assert!(!s.chat_delivery_degraded("c-remote"));

        // Queued = pending send + degraded path — and degradation HOLDS the
        // overlay past the grace window instead of silently expiring (the
        // no-trace hole).
        s.connectivity.state = ConnectivityState::Offline;
        s.begin_pending_send("c-remote", "m1", now - TimeDelta::seconds(200));
        assert!(s.send_pending("c-remote", now));
        assert!(s.send_queued("c-remote", now));
        // Past the grace: the explicit failed state surfaces alongside.
        assert!(s.send_undelivered("c-remote", now));
        // Retry restarts the clock: back to Queued, no longer failed.
        s.retry_pending_send("c-remote", now);
        assert!(!s.send_undelivered("c-remote", now));
        assert!(s.send_queued("c-remote", now));
        // Path healed with a stale unacked send: the overlay expires after
        // the grace rather than holding forever.
        s.retry_pending_send("c-remote", now - TimeDelta::seconds(200));
        s.connectivity.state = ConnectivityState::Connected;
        assert!(!s.send_pending("c-remote", now));
        assert!(!s.send_queued("c-remote", now));
        // …but the explicit undelivered flag still tells the truth.
        assert!(s.send_undelivered("c-remote", now));
    }

    fn retry_notice(chat_id: &str) -> TurnRetryNotice {
        TurnRetryNotice {
            chat_id: chat_id.into(),
            retry_id: 1,
            attempt: 1,
            max_retries: 10,
            delay_ms: 500,
            retry_at_ms: 0,
            error: "429 overloaded".into(),
        }
    }

    #[test]
    fn a_watched_subagent_keeps_its_own_retry_notice_until_it_is_unwatched() {
        let mut s = AppState {
            selected_chat: Some("c-1".into()),
            ..AppState::default()
        };
        s.sub_transcripts.insert("c-1-sub".into(), Vec::new());

        s.apply_turn_retry(retry_notice("c-1-sub"));
        // Neither the selected chat's chip nor an unwatched doc picks it up.
        s.apply_turn_retry(retry_notice("c-other"));
        assert!(s.turn_retry.is_none());
        assert_eq!(s.sub_retry("c-1-sub"), Some(&retry_notice("c-1-sub")));
        assert!(s.sub_retry("c-other").is_none());

        s.unwatch_subagent_doc("c-1-sub");
        assert!(s.sub_retry("c-1-sub").is_none());
    }

    #[test]
    fn an_accepted_retry_now_clears_the_live_banner() {
        let mut s = AppState {
            selected_chat: Some("c-1".into()),
            ..AppState::default()
        };
        s.apply_turn_retry(retry_notice("c-1"));
        assert!(s.turn_retry.is_some());

        s.clear_turn_retry("c-1", 1);
        assert!(s.turn_retry.is_none());
    }

    /// The reply to a click names the backoff the click was drawn for. When
    /// the next failure armed a new backoff before the reply landed, the
    /// banner on screen is that newer one's, and it keeps its wait.
    #[test]
    fn an_older_click_s_reply_leaves_a_newer_backoff_s_banner_standing() {
        let mut s = AppState {
            selected_chat: Some("c-1".into()),
            ..AppState::default()
        };
        let second = TurnRetryNotice {
            retry_id: 2,
            ..retry_notice("c-1")
        };
        s.apply_turn_retry(retry_notice("c-1"));
        s.apply_turn_retry(second.clone());
        assert_eq!(
            s.turn_retry.as_ref(),
            Some(&second),
            "premise: the newer backoff is on screen"
        );

        s.clear_turn_retry("c-1", 1);
        assert_eq!(
            s.turn_retry.as_ref(),
            Some(&second),
            "the click drawn for the first backoff retires nothing"
        );

        s.clear_turn_retry("c-1", 2);
        assert!(s.turn_retry.is_none());
    }
}
