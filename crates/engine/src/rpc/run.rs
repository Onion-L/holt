//! The queue/Turn lifecycle: queue commands, attended sends, worktree
//! intents, the queue watches, and the run entry points.

use chrono::Utc;
use holt_doc::{MessagePart, MessageRole, SessionCommandPayload, SessionMessageEntry};
use holt_proto::{
    Chat, ChatConfig, PendingKind, RunOutcome, RunRequest, SessionStatus, Space, TitleSource,
};
use holt_rpc::{RpcError, RpcReply};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio_util::sync::CancellationToken;

use super::required_string;
use crate::EngineService;
use crate::agent::{AgentRun, ChatRuntime};
use crate::store::persist_spaces;
use holt_core::agent::types::AgentMessage;

/// Keyed async locks with entry cleanup — the once-only step two racing
/// callers must not both run. Held through [`KeyedPermit`]; the entry
/// leaves the map when its last holder is gone, so a key per send never
/// grows the map. Two callers use it (dynamic-orchestration task 13):
///
/// - per CHAT around session-worktree materialization: a main Turn's
///   admission and a side-chat task's directory preparation share one
///   lock, so `git worktree add` never runs twice for one chat (the
///   second would fail on the path the first just created);
/// - per REQUEST around a task's creation, so a create submitted twice
///   under one requestId mints one task — the loser waits and takes the
///   receipt path.
///
/// A permit is held only across the critical step; nothing inside it waits
/// on a user, a model, or another keyed lock of the same set.
#[derive(Default)]
pub(crate) struct KeyedLocks {
    locks: std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl KeyedLocks {
    /// Take the lock for `key`, waiting for a holder to release it. The
    /// returned permit owns the critical section; dropping it releases.
    pub(crate) async fn hold(&self, key: &str) -> KeyedPermit<'_> {
        let lock = {
            let mut locks = self.locks.lock().unwrap_or_else(|error| error.into_inner());
            Arc::clone(locks.entry(key.to_string()).or_default())
        };
        KeyedPermit {
            _permit: lock.clone().lock_owned().await,
            key: key.to_string(),
            locks: &self.locks,
        }
    }
}

/// One held keyed lock: the critical section's ownership token.
pub(crate) struct KeyedPermit<'a> {
    _permit: tokio::sync::OwnedMutexGuard<()>,
    key: String,
    locks: &'a std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl Drop for KeyedPermit<'_> {
    fn drop(&mut self) {
        let _ = self.locks.lock().map(|mut locks| {
            // Runs before the fields drop, so the map's own Arc plus this
            // permit's is everyone: nothing else holds or waits on the
            // entry, and it goes.
            if locks
                .get(&self.key)
                .is_some_and(|entry| Arc::strong_count(entry) <= 2)
            {
                locks.remove(&self.key);
            }
        });
    }
}

struct RewindHold {
    chat: Arc<ChatRuntime>,
}

impl Drop for RewindHold {
    fn drop(&mut self) {
        self.chat
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .release_rewind_hold();
    }
}

impl EngineService {
    /// A queued run built from the chat's stored config with a prompt
    /// swapped in — the one shape every engine-side enqueue uses (the
    /// composer's sends arrive pre-built; the plan follow-up and the Key
    /// request's settle notices build here).
    pub(crate) fn queued_run_request(
        config: &holt_proto::ChatConfig,
        prompt: &str,
        cwd: String,
    ) -> RunRequest {
        RunRequest {
            prompt: prompt.to_string(),
            provider: config.provider.clone(),
            model: config.model.clone(),
            reasoning: config.reasoning,
            model_options: config.model_options.clone(),
            cwd,
            permission_mode: config.permission_mode,
            auto_approve: false,
            attachments: Vec::new(),
            worktree: None,
            workflow_requested: false,
        }
    }

    /// An attended send (ADR-attended-sends-run-through-a-paused-queue): a first acceptance arriving while the
    /// chat's execution channel is settled and the queue is paused. Prep
    /// that has not reached the admission checkpoint still occupies the
    /// channel through the driver, so `driver_running` must be quiet too.
    pub(crate) fn attended_send(chat: &ChatRuntime, queue: &crate::queue::Queue) -> bool {
        queue.paused() && queue.idle() && !chat.driver_running.load(Ordering::Acquire)
    }

    /// The one engine-side enqueue path for a run command: the composer's
    /// `Run` and the Key request's settle notice both queue through here,
    /// so attended-send and admission semantics cannot drift apart.
    pub(super) fn enqueue_run(
        &self,
        chat: Arc<ChatRuntime>,
        request: RunRequest,
        message_id: String,
    ) -> Result<(), RpcError> {
        if message_id.trim().is_empty() || request.prompt.trim().is_empty() {
            return Err(RpcError::BadParams(
                "messageId and prompt must not be empty".into(),
            ));
        }
        // Session worktrees (ADR-session-worktrees-are-chat-owned-isolation): the isolation intent persists at
        // command acceptance, before the run becomes durable queue work — a
        // crash between the ledger write and admission must not drop it
        // (recovery clears `started` without re-reading the spec).
        if let Some(spec) = &request.worktree {
            self.absorb_worktree_intent(&chat, spec)?;
        }
        {
            let mut queue = chat.queue.lock().unwrap_or_else(|e| e.into_inner());
            if chat.is_removed() {
                return Err(RpcError::Failed("chat was deleted".into()));
            }
            let attended = Self::attended_send(&chat, &queue);
            queue.enqueue(
                request,
                message_id,
                PendingKind::Ordinary,
                None,
                None,
                attended,
            )?;
        }
        self.kick_queue(chat);
        Ok(())
    }

    /// If settled main-timeline records wait unconsumed and the main queue
    /// is settled/empty (the previous main work ended), enqueue one
    /// follow-up main Turn so the new records are absorbed and handled
    /// instead of sitting until the user happens to send again (task 31).
    /// No-op while a Turn is active/queued, paused, removed, or when the
    /// first pending record still waits for its answer.
    pub(crate) async fn continue_main_after_timeline(&self, chat_id: &str) {
        let _single = self
            .task_create_locks
            .hold(&format!("timeline-followup:{chat_id}"))
            .await;
        let Some(chat) = self.runtime.live_chat(chat_id) else {
            return;
        };
        if chat.is_removed() {
            return;
        }
        let Some(collection) = self.runtime.existing_task_collection(chat_id) else {
            return;
        };
        if crate::orchestration::timeline::pending_messages(&collection).is_empty() {
            return;
        }
        {
            let queue = chat.queue.lock().unwrap_or_else(|error| error.into_inner());
            if queue.paused() || !queue.idle() || queue.has_queued_work() {
                return;
            }
        }
        if chat
            .driver_running
            .load(std::sync::atomic::Ordering::Acquire)
        {
            // The worker calls this after finish_driver has cleared its
            // active item but driver_running is still true for this task;
            // a preparing admission also holds `has_queued_work`. Only an
            // idle-between-iterations worker reaches here with no queued
            // work; an outside caller with a live worker (between its
            // head pop and begin_driver) is rare, and the worker's own
            // post-settle call covers it.
        }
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
            return;
        };
        let cwd = match self.resolve_task_cwd(chat_id).await {
            Ok(cwd) => cwd,
            Err(_) => return,
        };
        let request = RunRequest {
            prompt: "New main-chat timeline records (busy-time exchanges and task reports) are \
pending. Absorb them in intake order: acknowledge what was already discussed or executed, and \
continue the main conversation without repeating any executed action."
                .to_string(),
            provider: config.provider.clone(),
            model: config.model.clone(),
            reasoning: config.reasoning,
            model_options: serde_json::Map::new(),
            cwd,
            permission_mode: config.permission_mode,
            auto_approve: false,
            attachments: Vec::new(),
            worktree: None,
            workflow_requested: false,
        };
        let message_id = format!("timeline-followup-{}", uuid::Uuid::new_v4());
        // Re-check queue and driver state inside the queue lock after
        // `resolve_task_cwd().await`: never lift a user pause or queue beside
        // work that arrived during preparation.
        let enqueued = {
            let mut queue = chat.queue.lock().unwrap_or_else(|error| error.into_inner());
            // Omit `driver_running` here: the worker itself calls this after
            // clearing its active item while still holding `driver_running`,
            // and `attended = false` ensures a paused queue is never lifted.
            if chat.is_removed() || queue.paused() || !queue.idle() || queue.has_queued_work() {
                return;
            }
            if let Err(error) = queue.enqueue(
                request,
                message_id,
                PendingKind::Ordinary,
                None,
                None,
                false,
            ) {
                tracing::warn!(
                    target: "holt::orchestration",
                    chat_id,
                    %error,
                    "a main-chat timeline follow-up could not be queued"
                );
                return;
            }
            true
        };
        if enqueued {
            self.kick_queue(chat);
        }
    }

    /// Persist the session-worktree isolation intent at acceptance: an unset
    /// intent fills, an equal one is idempotent, a different one is rejected —
    /// the intent is chat-owned and never overwritten. A registry row is
    /// minted when `createChat` never arrived (the mutate is best-effort), so
    /// the run cannot land on a rowless chat (ADR-session-worktrees-are-chat-owned-isolation).
    pub(crate) fn absorb_worktree_intent(
        &self,
        chat: &Arc<ChatRuntime>,
        spec: &holt_proto::WorktreeSpec,
    ) -> Result<(), RpcError> {
        if chat.is_removed() {
            return Err(RpcError::Failed("chat was deleted".into()));
        }
        let _chats_store = self
            .runtime
            .chats_store
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if chat.is_removed() {
            return Err(RpcError::Failed("chat was deleted".into()));
        }
        {
            let mut chats = self
                .runtime
                .chats
                .write()
                .unwrap_or_else(|e| e.into_inner());
            match chats.iter_mut().find(|row| row.id == chat.chat_id) {
                Some(row) => match &row.worktree {
                    None => row.worktree = Some(spec.clone()),
                    Some(existing) if existing == spec => {}
                    Some(existing) => {
                        return Err(RpcError::BadParams(format!(
                            "chat is already bound to a different session worktree (base {} of {})",
                            existing.base, existing.repo_path
                        )));
                    }
                },
                None => chats.push(Chat {
                    id: chat.chat_id.clone(),
                    device_id: self.engine_info.device_id.clone(),
                    title: None,
                    title_source: TitleSource::Automatic,
                    title_task_started: false,
                    archived: false,
                    pinned: false,
                    cwd: Some(spec.repo_path.clone()),
                    branch: None,
                    checkout_id: None,
                    source_context: None,
                    config: None,
                    last_message_preview: None,
                    last_message_at: None,
                    created_at: Utc::now(),
                    space_id: None,
                    last_seen_at: None,
                    room_gen: None,
                    compact_before_next_turn: false,
                    plan_mode: None,
                    provider_mode: false,
                    worktree: Some(spec.clone()),
                    routine_run: None,
                    goal: None,
                }),
            }
        }
        crate::store::persist_chats(
            &self.data_dir,
            &self.runtime.chats.read().unwrap_or_else(|e| e.into_inner()),
        )
        .map_err(|error| RpcError::Failed(error.to_string()))?;
        self.runtime.publish_chats();
        Ok(())
    }

    /// The chat's persisted isolation intent, if any — the single source the
    /// admission resolves the working directory from.
    fn worktree_intent(&self, chat_id: &str) -> Option<holt_proto::WorktreeSpec> {
        let chats = self.runtime.chats.read().unwrap_or_else(|e| e.into_inner());
        chats
            .iter()
            .find(|row| row.id == chat_id)
            .and_then(|row| row.worktree.clone())
    }

    /// A Home chat's working directory (ADR-home-space-for-project-less-chats,
    /// amended): `<data_dir>/workspace/<chatId>` instead of the Home space's
    /// shared folder. Only the request that names the Home path is re-targeted
    /// — the composer's shape, which knows the space but not the folder — and
    /// only when the row says the chat owns a folder: a chat minted before the
    /// amendment keeps the folder its files already live in, and an explicit
    /// `cwd` from any client still wins.
    fn resolve_home_cwd(&self, chat_id: &str, requested: &str) -> Result<String, RpcError> {
        let home = crate::home_space_path(&self.data_dir)
            .to_string_lossy()
            .into_owned();
        let per_chat = crate::home_chat_path(&self.data_dir, chat_id)
            .to_string_lossy()
            .into_owned();
        let names_home = requested == home;
        let owns_folder = {
            let chats = self.runtime.chats.read().unwrap_or_else(|e| e.into_inner());
            match chats.iter().find(|row| row.id == chat_id) {
                Some(row) => {
                    row.space_id.as_deref() == Some(holt_proto::HOME_SPACE_ID)
                        && row.cwd.as_deref() == Some(per_chat.as_str())
                }
                // The best-effort `createChat` never landed: a Home-path
                // request is the only signal that this is a project-less chat.
                None => true,
            }
        };
        if !names_home || !owns_folder {
            return Ok(requested.to_string());
        }
        std::fs::create_dir_all(&per_chat)
            .map_err(|error| RpcError::Failed(format!("could not create {per_chat}: {error}")))?;
        Ok(per_chat)
    }

    /// The working directory a task of `chat_id` runs in
    /// (dynamic-orchestration §3.3 pt 1; task 13): the main chat's own
    /// settled directory — never one a request names. A Home chat gets its
    /// per-chat folder (created on demand, the admission's own
    /// resolution), a chat with a session-worktree intent gets its
    /// materialized worktree (prepared at most once, shared with the main
    /// Turn's admission through the chat's `worktree_preparation` lock), and
    /// the resolved
    /// directory lands on the chat row the way admission records it, so
    /// every later task run and Turn reads the same path. A worktree that
    /// cannot be prepared is a preparation failure, reported as its own
    /// reason.
    pub(super) async fn resolve_task_cwd(&self, chat_id: &str) -> Result<String, RpcError> {
        let chat = self.runtime.live_chat(chat_id).ok_or_else(|| {
            RpcError::Failed(format!(
                "chat {chat_id} is not registered; a task has no working directory to run in"
            ))
        })?;
        if chat.is_removed() {
            return Err(RpcError::Failed("chat was deleted".into()));
        }
        let (settled, intent) = {
            let chats = self.runtime.chats.read().unwrap_or_else(|e| e.into_inner());
            let row = chats
                .iter()
                .find(|row| row.id == chat_id)
                .ok_or_else(|| RpcError::Failed(format!("chat {chat_id} is not registered")))?;
            (row.cwd.clone(), row.worktree.clone())
        };
        let Some(settled) = settled.filter(|cwd| !cwd.trim().is_empty()) else {
            return Err(RpcError::Failed(format!(
                "chat {chat_id} has no working directory; a task cannot run before the chat has \
                 one"
            )));
        };
        let mut cwd = self.resolve_home_cwd(chat_id, &settled)?;
        let mut worktree_space = None;
        if let Some(spec) = intent {
            let (worktree_cwd, space) =
                self.prepare_worktree(chat_id, &spec)
                    .await
                    .map_err(|error| {
                        RpcError::Failed(format!("Session worktree could not be prepared: {error}"))
                    })?;
            cwd = worktree_cwd;
            worktree_space = Some(space);
        }
        // Record the resolved directory on the row exactly as admission
        // does, so the task run (which reads the row) and every later Turn
        // agree on where this chat works.
        if cwd != settled || worktree_space.is_some() {
            {
                let mut chats = self
                    .runtime
                    .chats
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(row) = chats.iter_mut().find(|row| row.id == chat_id) {
                    row.cwd = Some(cwd.clone());
                    if let Some(space) = &worktree_space {
                        row.space_id = Some(space.id.clone());
                        row.checkout_id = space.checkout_id.clone();
                    }
                }
            }
            self.runtime
                .persist_chats_locked()
                .map_err(|error| RpcError::Failed(error.to_string()))?;
            self.runtime.publish_chats();
        }
        Ok(cwd)
    }

    /// Materialize the chat's session worktree and register its Space
    /// under the chat's preparation lock ([`KeyedLocks`]) — the once-only
    /// step both a main Turn's admission and a task's directory
    /// preparation share (ADR-session-worktrees-are-chat-owned-isolation).
    /// A materialization or registration failure is the caller's
    /// preparation failure.
    async fn prepare_worktree(
        &self,
        chat_id: &str,
        spec: &holt_proto::WorktreeSpec,
    ) -> Result<(String, Space), String> {
        let _preparing = self.worktree_preparation.hold(chat_id).await;
        let worktree_cwd = self
            .git
            .materialize_worktree(
                &spec.repo_path,
                &spec.base,
                chat_id,
                &self.data_dir.join("worktrees"),
            )
            .await?;
        let space = self
            .ensure_worktree_space(chat_id, &worktree_cwd)
            .map_err(|error| error.to_string())?;
        Ok((worktree_cwd, space))
    }

    /// The chat's dedicated worktree Space (ADR-session-worktrees-are-chat-owned-isolation): an ensure-style lookup
    /// over the same registry `createSpace` serves. The same id at the same
    /// path, or the same (device, path) under any id, reuses the existing row;
    /// the same id at a DIFFERENT path is registration damage and fails the
    /// Turn. Persisting the Space before the chat re-parents keeps a
    /// mid-failure world consistent — an unclaimed Space row is harmless and
    /// gets reused.
    fn ensure_worktree_space(&self, chat_id: &str, worktree_path: &str) -> Result<Space, RpcError> {
        let space_id = format!("wt-{chat_id}");
        let device_id = self.engine_info.device_id.clone();
        let git_dir = crate::git::discover_git_dir(std::path::Path::new(worktree_path));
        let checkout_id = git_dir
            .as_ref()
            .map(|git_dir| crate::git::checkout_identity(&device_id, git_dir));
        let mut spaces = self
            .spaces
            .write()
            .map_err(|_| RpcError::Failed("spaces lock poisoned".into()))?;
        if let Some(index) = spaces.iter().position(|space| space.id == space_id) {
            let existing = &mut spaces[index];
            if existing.path != worktree_path {
                return Err(RpcError::Failed(format!(
                    "worktree space {space_id} is bound to another path ({})",
                    existing.path
                )));
            }
            let changed =
                existing.git_detected != git_dir.is_some() || existing.checkout_id != checkout_id;
            if changed {
                existing.git_detected = git_dir.is_some();
                existing.git_checked_at = Some(Utc::now());
                existing.checkout_id = checkout_id.clone();
                let refreshed = existing.clone();
                persist_spaces(&self.data_dir, &spaces)
                    .map_err(|error| RpcError::Failed(error.to_string()))?;
                let value = serde_json::to_value(&*spaces)
                    .map_err(|error| RpcError::Failed(error.to_string()))?;
                self.spaces_tx.send_replace(value);
                return Ok(refreshed);
            }
            return Ok(existing.clone());
        }
        if let Some(index) = spaces
            .iter()
            .position(|space| space.device_id == device_id && space.path == worktree_path)
        {
            let existing = &mut spaces[index];
            let changed =
                existing.git_detected != git_dir.is_some() || existing.checkout_id != checkout_id;
            if changed {
                existing.git_detected = git_dir.is_some();
                existing.git_checked_at = Some(Utc::now());
                existing.checkout_id = checkout_id.clone();
                let refreshed = existing.clone();
                persist_spaces(&self.data_dir, &spaces)
                    .map_err(|error| RpcError::Failed(error.to_string()))?;
                let value = serde_json::to_value(&*spaces)
                    .map_err(|error| RpcError::Failed(error.to_string()))?;
                self.spaces_tx.send_replace(value);
                return Ok(refreshed);
            }
            return Ok(existing.clone());
        }
        let space = Space {
            id: space_id,
            device_id,
            path: worktree_path.to_string(),
            name: None,
            git_detected: git_dir.is_some(),
            git_checked_at: None,
            checkout_id: checkout_id.clone(),
            created_at: Utc::now(),
        };
        spaces.push(space.clone());
        persist_spaces(&self.data_dir, &spaces).map_err(|error| {
            spaces.pop();
            RpcError::Failed(error.to_string())
        })?;
        let value =
            serde_json::to_value(&*spaces).map_err(|error| RpcError::Failed(error.to_string()))?;
        self.spaces_tx.send_replace(value);
        Ok(space)
    }

    /// Persist the visible record of a pre-execution preparation failure
    /// (ADR-session-worktrees-are-chat-owned-isolation): the user entry exactly as admission would have written it,
    /// plus one system Error entry carrying the reason. No Turn runs, so no
    /// History entry exists for the user message — the edit path treats such
    /// entries as transcript-only.
    fn persist_preparation_failure(
        &self,
        chat: Arc<ChatRuntime>,
        message_id: &str,
        parts: Vec<MessagePart>,
        timestamp: i64,
        reason: &str,
    ) {
        let user = SessionMessageEntry {
            id: message_id.to_string(),
            role: MessageRole::User,
            parts,
            created_at: timestamp,
            device_id: self.engine_info.device_id.clone(),
            status: None,
            continuation_of: None,
        };
        let error_entry = SessionMessageEntry {
            id: format!("{message_id}-prep-error"),
            role: MessageRole::System,
            parts: vec![MessagePart::Error {
                id: "e0".into(),
                message: reason.to_string(),
                details: None,
            }],
            created_at: timestamp,
            device_id: self.engine_info.device_id.clone(),
            status: None,
            continuation_of: None,
        };
        {
            let mut transcript = chat.transcript.write().unwrap_or_else(|e| e.into_inner());
            match transcript.iter_mut().find(|entry| entry.id == message_id) {
                Some(slot) => *slot = user,
                None => transcript.push(user),
            }
            transcript.push(error_entry);
        }
        chat.persist_entry(message_id);
        chat.persist_entry(&format!("{message_id}-prep-error"));
        self.runtime.publish_chats();
    }

    pub(super) async fn queue_command(
        &self,
        params: serde_json::Value,
    ) -> Result<RpcReply, RpcError> {
        let params: QueueCommandParams = serde_json::from_value(params)
            .map_err(|error| RpcError::BadParams(error.to_string()))?;
        if !crate::store::id_is_path_safe(&params.chat_id) {
            return Err(RpcError::BadParams("invalid chatId".into()));
        }
        let chat = self.runtime.chat(&params.chat_id);
        match params.command {
            SessionCommandPayload::Interrupt {} => {
                let mut queue = chat.queue.lock().unwrap_or_else(|e| e.into_inner());
                if chat.is_removed() {
                    return Err(RpcError::Failed("chat was deleted".into()));
                }
                let paused = queue.pause(true).and_then(|()| queue.mark_stopped());
                chat.cancel_turn();
                paused?;
            }
            SessionCommandPayload::Run {
                request,
                message_id,
            } => {
                self.enqueue_run(chat, request, message_id)?;
            }
            // The dedicated skill invocation command is retired (ADR-skill-invocation-is-an-inline-mention):
            // skills ride ordinary messages as inline `$` mentions. The
            // payload stays deserializable for old command ledgers.
            SessionCommandPayload::InvokeSkill { .. } => {
                return Err(RpcError::Failed(
                    "skill invocations are inline $ mentions now — send the text as an ordinary message".into(),
                ));
            }
            SessionCommandPayload::Steer {
                prompt,
                message_id,
                request,
            } => {
                // A request is a new prompt. Its message id, when the client
                // supplied one, is the queue identity so a delivery retry
                // dedupes. A message id without a request promotes that
                // pending item (Run now).
                let interrupt = if let Some(mut request) = request {
                    if prompt.trim().is_empty() {
                        return Err(RpcError::BadParams("prompt must not be empty".into()));
                    }
                    request.prompt = prompt;
                    if let Some(spec) = &request.worktree {
                        self.absorb_worktree_intent(&chat, spec)?;
                    }
                    let id = message_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                    let mut queue = chat.queue.lock().unwrap_or_else(|e| e.into_inner());
                    let duplicate = queue.has_accepted(&id);
                    if !duplicate {
                        queue.enqueue_priority(request, id.clone())?;
                    }
                    let started_is_this = queue.started_message_id() == Some(id.as_str());
                    // Redelivery of a prompt that is already running (or
                    // already finished) must not cancel that Turn. One that
                    // is still pending never got its interrupt, so finish it.
                    !duplicate || (queue.has_pending(&id) && !started_is_this)
                } else {
                    let id = message_id
                        .ok_or_else(|| RpcError::BadParams("steer request is required".into()))?;
                    let mut queue = chat.queue.lock().unwrap_or_else(|e| e.into_inner());
                    queue.promote(&id)?;
                    true
                };
                if interrupt {
                    let mut queue = chat.queue.lock().unwrap_or_else(|e| e.into_inner());
                    queue.pause(false)?;
                    queue.mark_stopped()?;
                    if let Some(cancel) = chat
                        .cancel
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .as_ref()
                    {
                        cancel.cancel();
                    }
                    drop(queue);
                    self.kick_queue(chat);
                }
            }
            SessionCommandPayload::RespondInput { .. } => {
                return Err(RpcError::Failed(
                    "input responses are not available yet".into(),
                ));
            }
            SessionCommandPayload::Compact {
                request,
                message_id,
            } => {
                // A manual Compaction joins the same ordered queue (ADR-compaction-is-not-a-turn
                // as amended by message-queue ticket 04): the driver admits
                // it in submission order and runs it outside the Turn model.
                // A pre-queue peer sends no id — mint one (no dedup possible
                // for its retries, same as any id-less command).
                let message_id = if message_id.trim().is_empty() {
                    uuid::Uuid::new_v4().to_string()
                } else {
                    message_id
                };
                if let Some(spec) = &request.worktree {
                    self.absorb_worktree_intent(&chat, spec)?;
                }
                {
                    let mut queue = chat.queue.lock().unwrap_or_else(|e| e.into_inner());
                    if chat.is_removed() {
                        return Err(RpcError::Failed("chat was deleted".into()));
                    }
                    // Manual Compaction keeps its strict submission order
                    // (ADR-compaction-is-not-a-turn): an attended /compact parks like any
                    // queued item, and Continue is its way forward.
                    queue.enqueue(request, message_id, PendingKind::Compact, None, None, false)?;
                }
                self.kick_queue(chat);
            }
        }
        RpcReply::value(&serde_json::json!({}))
    }

    /// Accept and launch one queued Turn — the driver's tail for ordinary
    /// messages. `parts` is the transcript user entry (the prompt text),
    /// `preview` the sidebar/title text, `prompt` the model-visible text —
    /// rebuilt at the admission checkpoint from the item the queue holds
    /// NOW, so an edit that landed mid-pick wins. Inline `$` skill mentions
    /// resolve here too (ADR-skill-invocation-is-an-inline-mention): every resolved mention's `<skill>` block
    /// is prepended to the prompt and seeded as the head of the run's own
    /// entry.
    #[expect(clippy::too_many_arguments)]
    pub(crate) async fn start_turn(
        &self,
        chat_id: &str,
        chat: Arc<ChatRuntime>,
        mut request: RunRequest,
        message_id: String,
        mut parts: Vec<MessagePart>,
        mut preview: String,
        mut prompt: String,
        mut title_prompt: Option<String>,
        cancel: CancellationToken,
        admission: crate::queue::Admission,
    ) -> Result<AgentRun, RpcError> {
        let resume = admission == crate::queue::Admission::Resume;
        // The model's endpoint and the key enter the run as one version of
        // the pair: a save in flight is never admitted half-applied.
        let (model, api_key) = self
            .providers
            .model_with_key(request.provider.as_str(), &request.model)
            .await;
        let Some(api_key) = api_key else {
            return Err(RpcError::Failed(format!(
                "provider {} is not configured",
                request.provider
            )));
        };
        let model = model.map_err(RpcError::BadParams)?;
        // A Home chat runs in its own folder (ADR-home-space-for-project-less-chats,
        // amended) — resolved before the admission checkpoint so a folder that
        // cannot be created fails the send instead of parking a started Turn.
        // The worktree arm below still owns the cwd outright when the chat
        // carries an isolation intent.
        request.cwd = self.resolve_home_cwd(chat_id, &request.cwd)?;
        let now = Utc::now();
        let timestamp = now.timestamp_millis().max(
            chat.transcript
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .rev()
                .find(|entry| entry.role == MessageRole::User)
                .map_or(0, |entry| entry.created_at.saturating_add(1)),
        );
        if cancel.is_cancelled() || chat.is_removed() {
            return Err(RpcError::Failed("Turn interrupted before execution".into()));
        }
        // The queued admission checkpoint: persist the pending-to-started
        // transition before anything Turn-shaped is built. The admitted item
        // comes back so an edit that landed between the queue pick and this
        // checkpoint wins — the Turn is built from the body the queue holds
        // now, not from the pick-time snapshot.
        let mut invocation: Vec<MessagePart> = Vec::new();
        let mentions: bool;
        // The queue-item shape the dispatch surface's mount condition reads
        // (task 28, §3.5) — captured from the admitted row, the same row
        // the queue would run next.
        let admitted_item: Option<holt_proto::PendingMessage>;
        {
            let admitted = {
                let mut queue = chat.queue.lock().unwrap_or_else(|e| e.into_inner());
                if cancel.is_cancelled() || chat.is_removed() {
                    return Err(RpcError::Failed("Turn interrupted before execution".into()));
                }
                let started = if resume {
                    queue.mark_resumed(&message_id)?
                } else {
                    queue.start(&message_id, timestamp)?
                };
                queue.driver_phase(&message_id, Some(holt_proto::GoalActivityPhase::Working));
                started
            };
            admitted_item = Some(admitted.message.clone());
            match admitted.message.kind {
                PendingKind::Ordinary | PendingKind::Skill => {
                    // Pending Skill items no longer exist (load-time
                    // migration, ADR-skill-invocation-is-an-inline-mention); the arm stays for the enum.
                    let current = admitted.message.request.prompt;
                    if current != prompt {
                        prompt = current.clone();
                        preview = current.clone();
                        // The queued entry's transcript shape is one text
                        // part, plus a goal continuation's round tag.
                        parts.retain(|part| !matches!(part, MessagePart::Text { .. }));
                        parts.insert(
                            0,
                            MessagePart::Text {
                                id: "t0".into(),
                                text: current.clone(),
                            },
                        );
                        title_prompt = Some(current);
                    }
                    // A resumed Turn's prompt is already in the History,
                    // its mentions resolved at first admission.
                    mentions = !resume;
                }
                // Manual Compaction is admitted by the driver itself — it
                // never becomes a Turn (ADR-compaction-is-not-a-turn).
                PendingKind::Compact => unreachable!("Compaction never enters start_turn"),
            }
        }

        // Session worktrees (ADR-session-worktrees-are-chat-owned-isolation): the chat's persisted isolation intent
        // — not the request's cwd — decides where this run executes. The
        // request carries no spec on later sends, so a message queued behind
        // the creating one, or sent after a failed materialization, still
        // resolves through the intent and can never fall back to the main
        // checkout. Materialization happens at drain time.
        if let Some(spec) = &request.worktree {
            // Goal creation journals the first Run with its intent in the
            // same queue record. Absorb it here on both admission paths,
            // including recovery before materialization ever ran.
            self.absorb_worktree_intent(&chat, spec)?;
        }
        let intent = self.worktree_intent(chat_id);
        let mut preparation_failure: Option<String> = None;
        let mut worktree_space = None;
        if let Some(spec) = intent {
            // Through the chat's preparation lock: a side-chat task's
            // directory preparation races this admission for the same
            // first materialization, and only one of them may run it.
            match self.prepare_worktree(chat_id, &spec).await {
                Ok((worktree_cwd, space)) => {
                    // A Stop during materialization must not launch the Turn
                    // afterwards; the worktree itself stays for reuse.
                    if cancel.is_cancelled() || chat.is_removed() {
                        return Err(RpcError::Failed("Turn interrupted before execution".into()));
                    }
                    request.cwd = worktree_cwd;
                    worktree_space = Some(space);
                }
                Err(error) => preparation_failure = Some(error),
            }
        }
        if preparation_failure.is_none() && (cancel.is_cancelled() || chat.is_removed()) {
            return Err(RpcError::Failed("Turn interrupted before execution".into()));
        }
        // Inline mentions resolve against a fresh catalog at admission —
        // against the RESOLVED working directory, so a worktree chat's
        // project skills come from the worktree: resolved `<skill>` blocks
        // prepend the model-visible prompt and seed the run entry's opening
        // chips; unresolved mentions stay ordinary text.
        if mentions && preparation_failure.is_none() {
            let (model_prompt, chips) = self
                .skills
                .resolve_prompt_mentions(&request.cwd, &prompt)
                .await;
            prompt = model_prompt;
            invocation = chips;
        }
        if let Some(error) = preparation_failure {
            let reason = format!("Session worktree could not be prepared: {error}");
            self.persist_preparation_failure(chat.clone(), &message_id, parts, timestamp, &reason);
            return Err(RpcError::Failed(reason));
        }
        let baseline = self.git.turn_baseline(&request.cwd).await.ok();
        // Resolve live checkout identity only when this message reaches
        // admission. A pending message does not own a Turn baseline.
        let source = self
            .git
            .turn_source_context(&request.cwd, &self.engine_info.device_id)
            .await;
        // Title task (ADR-automatic-titles-run-outside-pi-hooks): resolve its inputs only when the row could
        // still be eligible, so later prompts never touch title settings.
        // Every failure here is silent — a missing or invalid title model
        // must never fail the Turn.
        let mut title_spec = if title_prompt.is_some() && self.title_may_be_eligible(chat_id, &chat)
        {
            self.prepare_title_task(chat_id, &chat, title_prompt.as_deref().unwrap_or_default())
                .await
        } else {
            None
        };

        // No runtime-wide lock spans admission (ADR-transcript-append-only-log-per-chat-lock): the registry
        // write serializes on `chats_store`, the user entry on the chat's
        // own persistence lock, and the driver's per-chat execution mutex
        // already orders this chat's runs.
        let mut title_spawn = None;
        // The Turn's mode snapshot (ADR-permission-modes-gate-mutations-no-os-sandbox): the stored mode, or the
        // sticky default for a row without a config yet. Taken at
        // acceptance — a switch after this point affects only the next
        // Turn.
        let mut mode = self.mode_default.get();
        // The Turn's Plan Mode snapshot (ADR-plan-mode-is-an-independent-approval-checkpoint): planning at admission
        // makes this a planning Turn; a mid-Turn switch lands from the
        // next Turn exactly like the mode beside it.
        let mut planning = false;
        // The Turn's Provider Mode snapshot (ADR-provider-mode-is-a-chat-mode), taken at
        // acceptance like the permission mode and Plan Mode.
        let mut provider_mode = false;
        // Whether this Turn runs a Routine (ADR-routines-fire-in-process-and-coalesce-missed-fires):
        // a run Chat carries the marker beside its row.
        let mut routine_run = false;
        {
            let mut chats = self
                .runtime
                .chats
                .write()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(row) = chats.iter_mut().find(|row| row.id == chat_id) {
                row.cwd = Some(request.cwd.clone());
                if let Some(source) = source {
                    row.branch = Some(source.branch.clone());
                    row.source_context = Some(source);
                } else {
                    row.branch = None;
                    row.source_context = None;
                }
                routine_run = row.routine_run.is_some();
                // Session worktree (ADR-session-worktrees-are-chat-owned-isolation): re-parent to the worktree
                // Space and stamp the worktree's own checkout identity —
                // Changes matches diffs by checkout_id first, so a stale id
                // would keep matching the main checkout.
                if let Some(space) = &worktree_space {
                    row.space_id = Some(space.id.clone());
                    row.checkout_id = space.checkout_id.clone();
                }
                planning = row.plan_mode.is_some();
                provider_mode = row.provider_mode;
                // The permission mode is NOT the
                // request's to move (ADR-permission-modes-gate-mutations-no-os-sandbox): the stored mode is
                // authoritative — switches land through the mode RPC and
                // take effect from the next Turn — and a row without a
                // config yet inherits the sticky default, exactly like a
                // newly created chat.
                mode = row
                    .config
                    .as_ref()
                    .map(|config| config.permission_mode)
                    .unwrap_or(mode);
                let scope = row
                    .config
                    .as_ref()
                    .map(|config| config.scope)
                    .unwrap_or_default();
                row.config = Some(ChatConfig {
                    provider: request.provider.clone(),
                    model: request.model.clone(),
                    reasoning: request.reasoning,
                    model_options: request.model_options.clone(),
                    permission_mode: mode,
                    scope,
                });
                row.last_message_preview = Some(preview.chars().take(120).collect());
                row.last_message_at = Some(now);
                if row.title.is_none() {
                    // The fallback skips the composer's path-list trailer
                    // — a references-only send must not title the chat
                    // "Referenced paths:".
                    row.title = Some(crate::title_task::first_line_title(&preview));
                    // The first prompt is the only eligibility window:
                    // stamp the one-shot marker in the same write as the
                    // fallback title, so a second prompt can never start a
                    // second task and a restart never retries.
                    if let Some(spec) = title_spec.take()
                        && row.title_source == TitleSource::Automatic
                        && !row.title_task_started
                    {
                        row.title_task_started = true;
                        title_spawn = Some((spec, row.created_at));
                    }
                }
            }
        }
        self.runtime
            .persist_chats_locked()
            .map_err(|error| RpcError::Failed(error.to_string()))?;
        let had_baseline = baseline.is_some();
        if let Some(baseline) = baseline {
            self.turn_changes
                .begin(chat_id, &message_id, &request.cwd, baseline);
        }
        // The Turn's attribution recorder, resolved now that `begin` has
        // created the record: the run's tools record their write paths into
        // it, and the change set keeps only attributed files (another
        // chat's concurrent work in the same working tree must not land in
        // this Turn's card). A turn without a Git baseline has no change
        // set to filter — no recorder.
        if had_baseline {
            // Keep the chat's checkpoints bounded before this Turn adds to
            // them (ADR-step-checkpoints-in-a-chat-owned-object-store).
            let (data_dir, chat) = (self.data_dir.clone(), chat_id.to_string());
            let _ =
                tokio::task::spawn_blocking(move || crate::checkpoints::maintain(&data_dir, &chat))
                    .await;
        }
        let attribution = if had_baseline {
            self.turn_changes
                .attribution(chat_id, &message_id)
                .map(|set| {
                    crate::tools::ChangeAttribution::new(
                        set,
                        self.git.clone(),
                        crate::checkpoints::StepLog::new(&self.data_dir, chat_id, &message_id),
                    )
                })
        } else {
            None
        };
        let entry = SessionMessageEntry {
            id: message_id.clone(),
            role: MessageRole::User,
            parts,
            created_at: timestamp,
            device_id: self.engine_info.device_id.clone(),
            status: None,
            continuation_of: None,
        };
        // A resumed Turn's user entry is already on record; rewriting it
        // would restamp the message with the relaunch time.
        if !resume {
            let mut transcript = chat.transcript.write().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = transcript.iter_mut().find(|entry| entry.id == message_id) {
                *existing = entry;
            } else {
                transcript.push(entry);
            }
        }
        self.runtime.publish_chats();
        self.runtime.set_session(chat_id, SessionStatus::Working);
        // A run waiting on a question runs again with the next Turn.
        self.routines
            .move_run(chat_id, RunOutcome::Waiting, RunOutcome::Running);
        // Run acceptance rewrites the chat's config from the request, so the
        // chat's selection (the occupancy denominator's fallback) moves with
        // it.
        self.refresh_selected_model(chat_id);

        // The Title task runs in parallel with the Turn on its own token —
        // a Turn interrupt must not cancel it (only chat deletion does).
        if let Some((spec, generation)) = title_spawn {
            let token = CancellationToken::new();
            *chat.title_cancel.lock().unwrap_or_else(|e| e.into_inner()) = Some(token.clone());
            tokio::spawn(crate::title_task::run_title_task(
                self.runtime.clone(),
                spec,
                generation,
                token,
            ));
        }
        // The admitted user entry lands in the log now, complete at
        // creation (ADR-transcript-append-only-log-per-chat-lock) — not on the next run event.
        // A resumed Turn's fence is its resumption checkpoint above.
        if !resume {
            chat.persist_entry(&message_id);
        }
        // That write is the storage fence (issue #16): if the user entry
        // could not be saved, the Turn never launches — no model call on
        // storage the run cannot durably record. The item returns to the
        // queue parked with the refusal, so the actionable text reaches
        // the queue panel and survives a restart.
        if let Some(error) = chat
            .persistence_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            let reason = format!(
                "Conversation could not be saved ({error}). Restore storage and reopen Holt before continuing."
            );
            let retracted = {
                let mut queue = chat.queue.lock().unwrap_or_else(|e| e.into_inner());
                queue.retract(&message_id, reason.clone())
            };
            retracted?;
            return Err(RpcError::Failed(reason));
        }

        let runtime = self.runtime.clone();
        let chat_id = chat_id.to_string();
        // The dispatch surface's mount condition (task 28, §3.5): one
        // predicate over the admitted queue item, the /workflow flag, the
        // mode snapshots, and the routine marker — the same predicate the
        // Context preview reads, so the two tool lists cannot drift.
        let dispatch = crate::orchestration::tools::mounts(
            admitted_item.as_ref(),
            request.workflow_requested,
            planning,
            provider_mode,
            routine_run,
        );
        Ok(AgentRun {
            runtime,
            chat_id,
            chat,
            prompt,
            cwd: request.cwd,
            reasoning: request.reasoning,
            model,
            api_key,
            timestamp,
            cancel,
            skills: self.skills.clone(),
            invocation,
            permission_mode: mode,
            plan_mode: planning,
            provider_mode,
            // The admission-time backend snapshot (ADR-web-tools-full-text-ungated-pluggable-search): resolved
            // once here, so a settings change mid-Turn lands from the
            // next Turn — the same snapshot semantics as the mode.
            search_backend: self.search_backend(),
            providers: Some(Arc::clone(&self.providers)),
            attribution,
            stream_fn: self.runtime.stream_fn.clone(),
            resume,
            workflow_requested: request.workflow_requested,
            dispatch,
            background: Vec::new(),
        })
    }

    /// The rewind a user message defines (ADR-rewind-to-a-message-is-all-or-nothing): the
    /// conversation cut before it, every file its Turn and the later ones
    /// changed put back, and the change sets that die with the cut Turns.
    /// Read-only — the plan may run while a Turn is live; errors carry the
    /// refusal.
    async fn rewind_pending(
        &self,
        chat_id: &str,
        chat: &Arc<ChatRuntime>,
        message_id: &str,
    ) -> Result<
        (
            holt_proto::RewindReply,
            crate::rewind::Pending,
            std::collections::HashSet<String>,
        ),
        RpcError,
    > {
        let (created_at, cut_tool_calls) = {
            let transcript = chat.transcript.read().unwrap_or_else(|e| e.into_inner());
            let entry = transcript
                .iter()
                .find(|entry| entry.id == message_id)
                .ok_or_else(|| {
                    RpcError::Failed(
                        "that message is no longer in the conversation (compacted or rewound)"
                            .into(),
                    )
                })?;
            if entry.role != MessageRole::User {
                return Err(RpcError::Failed(
                    "only a user message can be rewound to".into(),
                ));
            }
            (
                entry.created_at,
                crate::rewind::cut_tool_calls(&transcript, message_id).map_err(RpcError::Failed)?,
            )
        };
        // The queue's own state feeds both the reply's summary and the
        // provisional-conflict rule below.
        let (will_stop_turn, pending_count) = {
            let queue = chat.queue.lock().unwrap_or_else(|e| e.into_inner());
            let preparing = chat
                .cancel
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some();
            (
                preparing || !queue.idle(),
                queue.snapshot().pending.len() as u32,
            )
        };
        let cut = {
            let history = chat.history.read().unwrap_or_else(|e| e.into_inner());
            // The transcript keeps every user bubble, but the replayed
            // History may not hold this one verbatim. Two shapes, and only
            // one refuses: a compaction absorbed it — a summary stamped
            // after the target stands in for content the cut would remove,
            // so cutting there would keep a summary of deleted conversation.
            // A message that never entered the History at all (a preparation
            // failure wrote the transcript entry and nothing else) cuts at
            // the next boundary and keeps the History exactly as it stands —
            // RewindCut's "a message that never ran" case. A message of the
            // Turn still running is absent the same way; its anchor arrives
            // with the settle the confirm waits out.
            if !history.iter().any(|message| {
                matches!(message, AgentMessage::User(user) if user.timestamp == created_at)
            }) {
                let absorbed = history.iter().any(|message| {
                    matches!(message, AgentMessage::Custom(custom)
                        if custom.role == "compactionSummary"
                            && custom
                                .value
                                .get("timestamp")
                                .and_then(serde_json::Value::as_i64)
                                .is_some_and(|stamped| stamped >= created_at))
                });
                if absorbed {
                    return Err(RpcError::Failed(
                        "that message was compacted away — the summary no longer holds it verbatim".into(),
                    ));
                }
            }
            crate::rewind::rewind_cut(&history, created_at)
        };
        if crate::checkpoints::dropped_until(&self.data_dir, chat_id)
            .is_some_and(|until| cut.boundary < until)
        {
            return Err(RpcError::Failed(
                "that message is older than the checkpoints this chat keeps".into(),
            ));
        }
        let (_, cut_turns) = crate::rewind::transcript_cut(
            &chat.transcript.read().unwrap_or_else(|e| e.into_inner()),
            message_id,
        )
        .map_err(RpcError::Failed)?;
        // A step of a cut Turn is undone by the Turn's own identity —
        // subagent steps carry the parent's message id. The clock clause
        // sweeps orphans a pruned Turn left in the log, which no transcript
        // entry names anymore.
        let cut_ids: std::collections::HashSet<&str> =
            cut_turns.iter().map(String::as_str).collect();
        let undone: Vec<_> = crate::checkpoints::load(&self.data_dir, chat_id)
            .into_iter()
            .filter(|step| {
                cut_ids.contains(step.message_id.as_str())
                    || (step.timestamp > cut.boundary && !cut.retained.contains(&step.tool_call_id))
            })
            .collect();
        let (mut reply, writes, workdir) = if undone.is_empty() {
            let reply = holt_proto::RewindReply {
                plan_id: String::new(),
                turns: cut_turns.len(),
                steps: 0,
                will_stop_turn: false,
                pending_count: 0,
                workflows_to_stop: Vec::new(),
                running_processes: 0,
                files: Vec::new(),
                conflicts: Vec::new(),
                applied: false,
            };
            (reply, Vec::new(), None)
        } else {
            let root = self.turn_change_root(chat_id)?;
            // The house-stable non-Git answer the change-set surface gives:
            // a work tree that can no longer be discovered must not surface
            // git2's raw message (the repo may simply be gone).
            if !self.git.is_work_tree(&root).await {
                return Err(RpcError::Failed(
                    super::git_surface::NON_GIT_CHANGE_SET_REASON.into(),
                ));
            }
            let workdir = self.git.workdir(&root).await.map_err(RpcError::Failed)?;
            let store = crate::checkpoints::store_dir(&self.data_dir, chat_id)
                .ok_or_else(|| RpcError::BadParams("invalid chatId".into()))?;
            let steps = undone.clone();
            let planned_in = workdir.clone();
            // Who else wrote the paths the cut would put back (task 20):
            // read with the plan, on the blocking thread.
            let relatives = steps
                .iter()
                .flat_map(|step| step.files.iter().map(|file| file.path.clone()))
                .collect::<std::collections::HashSet<_>>()
                .into_iter()
                .collect::<Vec<_>>();
            let landings = crate::turn_restore::undo_landings(&workdir, &relatives);
            let undoer = self.undoer_of(chat_id);
            let names = self.undo_names();
            let data_dir = self.data_dir.clone();
            let (mut reply, writes) = tokio::task::spawn_blocking(move || {
                let undo =
                    crate::turn_restore::undo_over(&data_dir, undoer, None, names, &landings);
                crate::rewind::plan(&planned_in, &store, &steps, &undo)
            })
            .await
            .map_err(|error| RpcError::Failed(format!("rewind task failed: {error}")))?;
            reply.turns = cut_turns.len();
            reply.steps = undone.len();
            (reply, writes, Some(workdir))
        };
        // What a confirm will do around the cut — the dialog's own lines.
        // A live Turn at plan time is expected: the confirm stops it, so
        // the plan says so instead of refusing (canceling the dialog must
        // leave the run untouched).
        reply.will_stop_turn = will_stop_turn;
        reply.pending_count = pending_count;
        reply.workflows_to_stop = self.runtime.workflows.cut_live(chat_id, &cut_tool_calls);
        reply.running_processes = self
            .background_rows()
            .into_iter()
            .filter(|row| {
                row.chat_id == chat_id
                    && row.running
                    && row.kind == holt_rpc::background::BackgroundProcessKind::Process
            })
            .count() as u32;
        // While a Turn runs, the conflict verdict is provisional: the run's
        // own in-flight writes read as Changed against the checkpoints, and
        // the confirm stops the run and re-derives — a real conflict refuses
        // there and re-opens the dialog. The plan must not dead-end on a
        // race the stop resolves.
        if will_stop_turn {
            reply.conflicts.clear();
        }
        let pending = crate::rewind::Pending {
            message_id: message_id.to_string(),
            created_at,
            cut_turns,
            workdir,
            writes,
            undone: undone.into_iter().map(|step| step.tool_call_id).collect(),
        };
        Ok((reply, pending, cut_tool_calls))
    }

    fn fence_rewind_execution<'a>(
        chat: &'a Arc<ChatRuntime>,
        execution: tokio::sync::MutexGuard<'a, ()>,
    ) -> Result<tokio::sync::MutexGuard<'a, ()>, RpcError> {
        let mut queue = chat.queue.lock().unwrap_or_else(|e| e.into_inner());
        // A restart's resumable started record has no live driver yet. It
        // cannot be cancelled or swept as pending work: let its ordinary
        // resume settle before planning another confirm.
        if queue.has_started_turn() {
            return Err(RpcError::Failed(
                "the chat's interrupted Turn has not settled; let it resume and rewind again"
                    .into(),
            ));
        }
        queue.hold_for_rewind();
        drop(queue);
        Ok(execution)
    }

    /// The execution and admission hold a rewind's confirm runs under. The
    /// hold is independent of the user's persisted pause: cancelling it or
    /// refusing the re-derived plan cannot undo a pause chosen meanwhile.
    /// A driver occupies execution before admission, so lock ownership —
    /// not `queue.idle()` — decides whether its token must be cancelled.
    async fn execution_for_rewind<'a>(
        &'a self,
        chat: &'a Arc<ChatRuntime>,
    ) -> Result<(tokio::sync::MutexGuard<'a, ()>, RewindHold), RpcError> {
        if let Ok(execution) = chat.execution.try_lock() {
            return match Self::fence_rewind_execution(chat, execution) {
                Ok(execution) => Ok((execution, RewindHold { chat: chat.clone() })),
                Err(error) => {
                    self.kick_queue(chat.clone());
                    Err(error)
                }
            };
        }
        {
            let mut queue = chat.queue.lock().unwrap_or_else(|e| e.into_inner());
            queue.mark_stopped()?;
            queue.hold_for_rewind();
        }
        let hold = RewindHold { chat: chat.clone() };
        if let Some(cancel) = chat
            .cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            cancel.cancel();
        }
        match tokio::time::timeout(std::time::Duration::from_secs(10), chat.execution.lock()).await
        {
            Ok(execution) => match Self::fence_rewind_execution(chat, execution) {
                Ok(execution) => Ok((execution, hold)),
                Err(error) => {
                    drop(hold);
                    self.kick_queue(chat.clone());
                    Err(error)
                }
            },
            Err(_) => {
                drop(hold);
                self.kick_queue(chat.clone());
                Err(RpcError::Failed(
                    "the chat's Turn did not settle; stop it and rewind again".into(),
                ))
            }
        }
    }

    /// Plan rewinding the chat to just before one user message
    /// (ADR-rewind-to-a-message-is-all-or-nothing): that message, its Turn,
    /// and everything after leave the conversation, and every file those
    /// Turns changed goes back. The plan is read-only — a Turn may keep
    /// running while the dialog is open, and canceling the dialog must
    /// leave the chat exactly as it was; the reply's summary fields say
    /// what a confirm will stop and delete. A clean plan is staged for
    /// `ConfirmRewind`.
    pub(super) async fn rewind_to_message(
        &self,
        params: serde_json::Value,
    ) -> Result<RpcReply, RpcError> {
        let chat_id = required_string(&params, "chatId")?.to_string();
        let message_id = required_string(&params, "messageId")?.to_string();
        if !crate::store::id_is_path_safe(&chat_id) {
            return Err(RpcError::BadParams("invalid chatId".into()));
        }
        let chat = self.runtime.chat(&chat_id);
        // Serialize planning and confirmation per chat. A newer plan cannot
        // replace the staged identity while its ConfirmRewind is in flight.
        let mut staged = chat.rewind.lock().await;
        // A failed plan leaves nothing staged: an earlier plan the user
        // abandoned must not survive a later ConfirmRewind ("staging
        // replaces any earlier plan" — replacing starts with clearing).
        *staged = None;
        let (mut reply, pending, _) = self.rewind_pending(&chat_id, &chat, &message_id).await?;
        // A plan a conflict refuses is never staged — there is nothing to
        // confirm. Staging replaces any earlier plan for this chat.
        if reply.conflicts.is_empty() {
            let plan_id = uuid::Uuid::new_v4().to_string();
            reply.plan_id = plan_id.clone();
            *staged = Some(crate::rewind::StagedRewind { plan_id, pending });
        }
        RpcReply::value(&reply)
    }

    /// Carry out the exact `planId` `RewindToMessage` staged. Planning and
    /// confirmation serialize per chat, so a newer plan cannot replace the
    /// target mid-confirm. Re-derivation happens before any destructive
    /// apply. The apply then writes `rewind.json`, stops cut workflows,
    /// sweeps the queue, and finishes files and conversation under one queue
    /// fence; any failure after the record lands keeps admission closed for
    /// load-time recovery.
    pub(super) async fn confirm_rewind(
        &self,
        params: serde_json::Value,
    ) -> Result<RpcReply, RpcError> {
        let chat_id = required_string(&params, "chatId")?.to_string();
        if !crate::store::id_is_path_safe(&chat_id) {
            return Err(RpcError::BadParams("invalid chatId".into()));
        }
        let chat = self.runtime.chat(&chat_id);
        let mut staged_plan = chat.rewind.lock().await;
        let Some(staged) = staged_plan.clone() else {
            return Err(RpcError::Failed(
                "no rewind is waiting to be confirmed".into(),
            ));
        };
        let plan_id = required_string(&params, "planId")?;
        if plan_id != staged.plan_id {
            return Err(RpcError::Failed(
                "that rewind plan was replaced; plan the rewind again".into(),
            ));
        }
        let (_execution, hold) = Self::execution_for_rewind(self, &chat).await?;
        // Re-derive before any destructive apply. The independent hold
        // releases on refusal without rewriting the user's pause.
        let (mut reply, pending, cut_tool_calls) = match self
            .rewind_pending(&chat_id, &chat, &staged.pending.message_id)
            .await
        {
            Ok(derived) => derived,
            Err(error) => {
                drop(hold);
                self.kick_queue(chat.clone());
                return Err(error);
            }
        };
        reply.plan_id = plan_id.to_string();
        if !reply.conflicts.is_empty() {
            drop(hold);
            self.kick_queue(chat.clone());
            return RpcReply::value(&reply);
        }

        // The tree is not the chat's alone (dynamic-orchestration task
        // 20): hold the write coordinator's locks over every path the
        // rewind writes, from here to the end of the writes, so no
        // command window and no landing write of a task, another chat, or
        // the editor crosses them. The locks are taken before the
        // conversation's own locks, and never waited for under them.
        let coordinator = crate::orchestration::writes::coordinator();
        let undoer = self.undoer_of(&chat_id);
        let locked_workdir = pending.workdir.clone();
        let landings = locked_workdir
            .as_deref()
            .map(|workdir| {
                crate::turn_restore::undo_landings(
                    workdir,
                    &pending
                        .writes
                        .iter()
                        .map(|write| write.path.clone())
                        .collect::<Vec<_>>(),
                )
            })
            .unwrap_or_default();
        let locked = if locked_workdir.is_some() {
            match super::undo::hold_for_undo(
                &coordinator,
                locked_workdir.as_deref().expect("a work tree"),
                &landings,
            )
            .await
            {
                Ok(locks) => Some(locks),
                Err(error) => {
                    drop(hold);
                    self.kick_queue(chat.clone());
                    return Err(error);
                }
            }
        } else {
            None
        };
        let before = landings
            .iter()
            .map(|path| {
                (
                    path.clone(),
                    crate::orchestration::writes::disk_version(path),
                )
            })
            .collect::<Vec<_>>();
        // Checked once more under the locks: another executor may have
        // written a path between the two derivations. Anything but the
        // same clean plan refuses whole, and nothing was written.
        let (recheck, fresh, _) = match self
            .rewind_pending(&chat_id, &chat, &staged.pending.message_id)
            .await
        {
            Ok(derived) => derived,
            Err(error) => {
                drop(locked);
                drop(hold);
                self.kick_queue(chat.clone());
                return Err(error);
            }
        };
        if !recheck.conflicts.is_empty() || fresh != pending {
            drop(locked);
            drop(hold);
            self.kick_queue(chat.clone());
            if !recheck.conflicts.is_empty() {
                let mut recheck = recheck;
                recheck.plan_id = plan_id.to_string();
                return RpcReply::value(&recheck);
            }
            return Err(RpcError::Failed(
                "the plan changed while confirming; plan the rewind again".into(),
            ));
        }

        // Match chat deletion's persistence → queue order. Keep both locks
        // through the durable record's lifetime so no delivery or append can
        // cross the sweep and the recorded conversation/files cut.
        let _persistence = chat.persistence.lock().unwrap_or_else(|e| e.into_inner());
        let mut queue = chat.queue.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(error) = crate::rewind::begin(&self.data_dir, &chat_id, &pending) {
            if crate::rewind::pending_exists(&self.data_dir, &chat_id) {
                queue.block_rewind_recovery(error.to_string());
            } else {
                drop(queue);
                drop(locked);
                drop(hold);
                self.kick_queue(chat.clone());
            }
            return Err(RpcError::Failed(format!("record the rewind: {error}")));
        }
        queue.begin_rewind_apply();
        self.runtime.workflows.stop_cut(&chat_id, &cut_tool_calls);
        if let Err(error) = queue.clear_pending_for_rewind() {
            queue.block_rewind_recovery(format!("clear the queue: {error}"));
            return Err(RpcError::Failed(format!("clear the queue: {error}")));
        }
        let applied = {
            let mut history = chat.history.write().unwrap_or_else(|e| e.into_inner());
            let mut transcript = chat.transcript.write().unwrap_or_else(|e| e.into_inner());
            crate::rewind::finish(
                &self.data_dir,
                &chat_id,
                &pending,
                &mut history,
                &mut transcript,
            )
        };
        let cut_turns = match applied {
            Ok(cut_turns) => cut_turns,
            Err(error) => {
                queue.block_rewind_recovery(error.clone());
                // What landed before the failure is on record like any
                // write: the recovery finishes from `rewind.json`.
                super::undo::record_undo(
                    &coordinator,
                    &undoer,
                    &pending.message_id,
                    "rewind",
                    &before,
                    locked.as_ref(),
                );
                return Err(RpcError::Failed(error));
            }
        };
        super::undo::record_undo(
            &coordinator,
            &undoer,
            &pending.message_id,
            "rewind",
            &before,
            locked.as_ref(),
        );
        chat.clear_persisted_parts();
        for message_id in &cut_turns {
            self.turn_changes.retract(&chat_id, message_id);
        }
        chat.publish();
        queue.finish_rewind_apply();
        drop(queue);
        crate::goal::refresh_projection(self, &chat);
        drop(hold);
        *staged_plan = None;
        RpcReply::value(&holt_proto::RewindReply {
            applied: true,
            ..reply
        })
    }

    /// The model config and cwd a queued follow-up runs with: exactly
    /// what the composer would send on this chat.
    pub(super) fn chat_run_target(
        &self,
        chat_id: &str,
    ) -> Result<(holt_proto::ChatConfig, String), RpcError> {
        let chats = self.runtime.chats.read().unwrap_or_else(|e| e.into_inner());
        let row = chats
            .iter()
            .find(|row| row.id == chat_id)
            .ok_or_else(|| RpcError::Failed("chat was deleted".into()))?;
        let config = row
            .config
            .clone()
            .ok_or_else(|| RpcError::Failed("the chat has no model config".into()))?;
        let cwd = row
            .cwd
            .clone()
            .unwrap_or_else(|| crate::local_fs::home_dir().unwrap_or_else(|| "/".to_string()));
        Ok((config, cwd))
    }

    pub(super) fn watch_message_queue(
        &self,
        params: serde_json::Value,
    ) -> Result<RpcReply, RpcError> {
        let chat_id = required_string(&params, "chatId")?;
        if !crate::store::id_is_path_safe(chat_id) {
            return Err(RpcError::BadParams("invalid chatId".into()));
        }
        let chat = self.runtime.chat(chat_id);
        crate::goal::refresh_projection(self, &chat);
        let receiver = chat
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .tx
            .subscribe();
        Ok(Self::watch_value(receiver))
    }

    /// Explicit report action: build a read-only next-request preview from
    /// current state. Unlike the usage watch, this may refresh the MCP tool
    /// snapshot; opening the report is the user's request for that detail.
    ///
    /// The target mirrors the frame's occupancy answer (`usage::watch_snapshot`):
    /// the request the queue runs next — the executing item first, then the
    /// pending head — and the chat's own selection once the queue is empty.
    /// A queued run on another model or folder is therefore what the report
    /// previews, not the composer's current pick.
    pub(super) async fn preview_chat_context(
        &self,
        params: serde_json::Value,
    ) -> Result<RpcReply, RpcError> {
        let chat_id = required_string(&params, "chatId")?;
        if !crate::store::id_is_path_safe(chat_id) {
            return Err(RpcError::BadParams("invalid chatId".into()));
        }
        let chat = self.runtime.chat(chat_id);
        let next_item = chat
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .next_item();
        let next = next_item.as_ref().map(|item| &item.request);
        let workflow_requested = next.is_some_and(|request| request.workflow_requested);
        let (stored_mode, plan_mode, provider_mode, config, cwd, routine_run) = {
            let chats = self.runtime.chats.read().unwrap_or_else(|e| e.into_inner());
            let Some(row) = chats.iter().find(|row| row.id == chat_id) else {
                return Err(RpcError::Failed("chat was deleted".into()));
            };
            (
                // The stored mode is authoritative for any target — a
                // request's own mode field is vestigial wire compat.
                row.config
                    .as_ref()
                    .map(|config| config.permission_mode)
                    .unwrap_or_else(|| self.mode_default.get()),
                row.plan_mode.is_some(),
                row.provider_mode,
                row.config.clone(),
                row.cwd.clone(),
                row.routine_run.is_some(),
            )
        };
        // The dispatch surface rides the same predicate the real Turn's
        // admission reads (task 28, §3.5): the queue item the preview
        // targets, the /workflow flag, the modes, and the routine marker.
        let dispatch = crate::orchestration::tools::mounts(
            next_item.as_ref(),
            workflow_requested,
            plan_mode,
            provider_mode,
            routine_run,
        );
        let (provider, model_id, reasoning, cwd) = match (&next, &config) {
            (Some(request), _) => (
                request.provider.0.clone(),
                request.model.clone(),
                request.reasoning,
                request.cwd.clone(),
            ),
            (None, Some(config)) => (
                config.provider.0.clone(),
                config.model.clone(),
                config.reasoning,
                cwd.unwrap_or_else(|| {
                    crate::local_fs::home_dir().unwrap_or_else(|| "/".to_string())
                }),
            ),
            // An empty queue and no stored config: there is no next request
            // to preview.
            (None, None) => {
                return Err(RpcError::Failed("the chat has no model config".into()));
            }
        };
        let model = self
            .providers
            .resolve_model(provider.as_str(), &model_id)
            .map_err(RpcError::BadParams)?;
        let unadvertised = self.runtime.unadvertised_skills();
        let (system_prompt, _) = crate::agent::run_system_prompt(
            &self.skills,
            &cwd,
            Some(model.context_window),
            &unadvertised,
        )
        .await;
        let stream_fn = self
            .runtime
            .stream_fn
            .clone()
            .unwrap_or_else(crate::stream::default_stream_fn);
        let assembly = crate::agent::MainContextAssembly {
            runtime: self.runtime.clone(),
            chat: chat.clone(),
            chat_id: chat_id.to_string(),
            cwd,
            reasoning,
            model: model.clone(),
            // The preview never reaches a provider. Delegation tools only
            // retain this value for a future call that cannot happen here.
            api_key: String::new(),
            skills: self.skills.clone(),
            permission_mode: stored_mode,
            plan_mode,
            provider_mode,
            workflow_requested,
            dispatch,
            mcp: Default::default(),
            preview: true,
            search_backend: self.search_backend(),
            providers: Some(self.providers.clone()),
            attribution: None,
            stream_fn,
            cancel: CancellationToken::new(),
            base_parts: Arc::new(std::sync::Mutex::new(Vec::new())),
            entry_id: "context-preview".into(),
        };
        let selection = self.runtime.mcp_selection(&chat, plan_mode, provider_mode);
        let pending = selection.names();
        let (base, model) =
            Self::assemble_preview_context(chat.clone(), assembly.clone(), system_prompt.clone())
                .await;
        if chat.is_removed() {
            return Err(RpcError::Failed("chat was deleted".into()));
        }
        let preview_cwd = assembly.cwd.clone();
        let base_snapshot = crate::usage::publish_context_preview(
            &chat,
            &model,
            &base,
            &preview_cwd,
            pending.clone(),
        );
        if pending.is_empty() {
            return RpcReply::value(base_snapshot.as_ref());
        }

        // Only the second pass touches MCP. The basic preview above is
        // already visible while these independent server snapshots load.
        let mut full_assembly = assembly;
        full_assembly.mcp = selection;
        let (full, model) =
            Self::assemble_preview_context(chat.clone(), full_assembly, system_prompt).await;
        if chat.is_removed() {
            return Err(RpcError::Failed("chat was deleted".into()));
        }
        let snapshot =
            crate::usage::publish_context_preview(&chat, &model, &full, &preview_cwd, Vec::new());
        RpcReply::value(snapshot.as_ref())
    }

    /// One preview pass over the shared real-Turn assembly. Repeating it with
    /// MCP leaves the System Prompt and persisted History unchanged.
    async fn assemble_preview_context(
        chat: Arc<ChatRuntime>,
        assembly: crate::agent::MainContextAssembly,
        system_prompt: String,
    ) -> (holt_core::ai::types::Context, holt_core::ai::types::Model) {
        let model = assembly.model.clone();
        let runtime = assembly.runtime.clone();
        let chat_id = assembly.chat_id.clone();
        let assembled = crate::agent::assemble_main_context(system_prompt, assembly).await;
        let crate::agent::AssembledMainContext {
            system_prompt,
            tools,
            mcp_bootstrap,
            mcp_installations: _,
            mcp_revoked_grants: _,
        } = assembled;
        let mut history = chat
            .history
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        // The Context preview uses the same timeline conversion/order as a
        // real main request (task 31), but never advances the cursor or
        // writes History: an unconsumed settled record shows up here as the
        // next main request would see it.
        if chat.is_main()
            && let Some(collection) = runtime.existing_task_collection(&chat_id)
        {
            history.extend(crate::orchestration::timeline::pending_messages(
                &collection,
            ));
        }
        let context = holt_core::ai::types::Context {
            system_prompt: Some(system_prompt),
            messages: crate::agent::convert_main_messages(history, mcp_bootstrap.as_deref()),
            tools: Some(tools.iter().map(|tool| tool.to_tool()).collect()),
        };
        (context, model)
    }

    pub(super) fn watch_chat_usage(&self, params: serde_json::Value) -> Result<RpcReply, RpcError> {
        let chat_id = required_string(&params, "chatId")?;
        if !crate::store::id_is_path_safe(chat_id) {
            return Err(RpcError::BadParams("invalid chatId".into()));
        }
        let chat = self.runtime.chat(chat_id);
        // The denominator's inputs are seeded here: opening the watch
        // is the one moment the engine holds both the model catalog
        // and the chat. From then on the frame reads the live queue
        // itself, so a queued run on another model moves the window
        // without any further bookkeeping.
        crate::usage::seed_occupancy(
            &chat,
            self.providers.context_windows().into_iter().collect(),
            self.selected_wire_model(chat_id),
        );
        // Subscribe first, then publish: the new receiver's opening
        // value is the frame seeded just above, and any other
        // subscriber on this chat simply gets the refresh too.
        let receiver = chat.usage_tx.subscribe();
        crate::usage::publish(&chat);
        Ok(Self::watch_value(receiver))
    }

    pub(super) async fn usage_stats(
        &self,
        params: serde_json::Value,
    ) -> Result<RpcReply, RpcError> {
        let params: UsageStatsParams = serde_json::from_value(params)
            .map_err(|error| RpcError::BadParams(error.to_string()))?;
        if !matches!(params.days, 7 | 30 | 90) {
            return Err(RpcError::BadParams(format!(
                "days must be 7, 30, or 90, got {}",
                params.days
            )));
        }
        // The aggregate walks every ledger on disk; like the other
        // blocking-FS reads, that runs off the async workers.
        let data_dir = self.data_dir.clone();
        let reply =
            tokio::task::spawn_blocking(move || crate::usage_stats::stats(&data_dir, params.days))
                .await
                .map_err(|error| RpcError::Failed(error.to_string()))?;
        RpcReply::value(&reply)
    }

    pub(super) fn watch_turn_terminal_events(&self) -> Result<RpcReply, RpcError> {
        let stream =
            futures::stream::unfold(self.turn_events.subscribe(), |mut receiver| async move {
                loop {
                    match receiver.recv().await {
                        Ok(event) => match serde_json::to_value(&event) {
                            Ok(value) => return Some((value, receiver)),
                            Err(_) => continue,
                        },
                        // A lagging subscriber drops what it missed —
                        // a consumer failure, never a Turn failure —
                        // and keeps receiving new events.
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            continue;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            return None;
                        }
                    }
                }
            });
        Ok(RpcReply::Stream(Box::pin(stream)))
    }

    pub(super) fn watch_turn_retry(&self) -> Result<RpcReply, RpcError> {
        let stream = futures::stream::unfold(
            self.runtime.retry_events.subscribe(),
            |mut receiver| async move {
                loop {
                    match receiver.recv().await {
                        Ok(notice) => match serde_json::to_value(&notice) {
                            Ok(value) => return Some((value, receiver)),
                            Err(_) => continue,
                        },
                        // A lagging subscriber drops what it missed —
                        // a consumer failure, never a run failure —
                        // and keeps receiving new notices.
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            continue;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            return None;
                        }
                    }
                }
            },
        );
        Ok(RpcReply::Stream(Box::pin(stream)))
    }

    /// Wake the provider backoff whose notice the click answered, named by
    /// `retryId`. A chat-scoped wake could not tell that click from one
    /// drawn for the backoff before it: the sleep it was drawn for ends,
    /// the next failure arms a new one, and the click on its way woke that
    /// one. An unloaded chat, a backoff that already ended, or one not yet
    /// armed is a benign false reply — the request is either already
    /// starting or was never the click's to wake.
    pub(super) fn retry_turn_now(&self, params: serde_json::Value) -> Result<RpcReply, RpcError> {
        let chat_id = required_string(&params, "chatId")?;
        if !crate::store::id_is_path_safe(chat_id) {
            return Err(RpcError::BadParams("invalid chatId".into()));
        }
        let retry_id = params
            .get("retryId")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| RpcError::BadParams("retryId is required".into()))?;
        let accepted = self
            .runtime
            .loaded_chat(chat_id)
            .filter(|chat| !chat.is_removed())
            .is_some_and(|chat| chat.retry_now(retry_id))
            || crate::orchestration::reply::retry_busy_reply_now(&self.runtime, chat_id, retry_id);
        RpcReply::value(&serde_json::json!({ "accepted": accepted }))
    }

    pub(super) fn continue_message_queue(
        &self,
        params: serde_json::Value,
    ) -> Result<RpcReply, RpcError> {
        let chat_id = required_string(&params, "chatId")?;
        if !crate::store::id_is_path_safe(chat_id) {
            return Err(RpcError::BadParams("invalid chatId".into()));
        }
        let chat = self.runtime.chat(chat_id);
        let snapshot = {
            let mut queue = chat.queue.lock().unwrap_or_else(|e| e.into_inner());
            if chat.is_removed() {
                return Err(RpcError::Failed("chat was deleted".into()));
            }
            // Continue lifts the single-run scope of an attended
            // send along with the pause (ADR-attended-sends-run-through-a-paused-queue); a later failure
            // pauses again.
            queue.resume()?;
            queue.snapshot()
        };
        self.kick_queue(chat);
        RpcReply::value(&snapshot)
    }

    pub(super) fn edit_queued_message(
        &self,
        params: serde_json::Value,
    ) -> Result<RpcReply, RpcError> {
        let chat_id = required_string(&params, "chatId")?;
        let message_id = required_string(&params, "messageId")?;
        let prompt = required_string(&params, "prompt")?;
        if !crate::store::id_is_path_safe(chat_id) {
            return Err(RpcError::BadParams("invalid chatId".into()));
        }
        let chat = self.runtime.chat(chat_id);
        let snapshot = {
            let mut queue = chat.queue.lock().unwrap_or_else(|e| e.into_inner());
            if chat.is_removed() {
                return Err(RpcError::Failed("chat was deleted".into()));
            }
            queue.edit(message_id, prompt.to_string())?;
            queue.snapshot()
        };
        RpcReply::value(&snapshot)
    }

    pub(super) fn delete_queued_message(
        &self,
        params: serde_json::Value,
    ) -> Result<RpcReply, RpcError> {
        let chat_id = required_string(&params, "chatId")?;
        let message_id = required_string(&params, "messageId")?;
        if !crate::store::id_is_path_safe(chat_id) {
            return Err(RpcError::BadParams("invalid chatId".into()));
        }
        let chat = self.runtime.chat(chat_id);
        let (snapshot, paused_goal) = {
            let mut queue = chat.queue.lock().unwrap_or_else(|e| e.into_inner());
            if chat.is_removed() {
                return Err(RpcError::Failed("chat was deleted".into()));
            }
            let paused_goal = queue.delete(message_id)?;
            (queue.snapshot(), paused_goal)
        };
        if paused_goal {
            crate::goal::after_goal_work_deleted(self, &chat);
        }
        RpcReply::value(&snapshot)
    }

    pub(super) fn reorder_queued_message(
        &self,
        params: serde_json::Value,
    ) -> Result<RpcReply, RpcError> {
        let chat_id = required_string(&params, "chatId")?;
        let message_id = required_string(&params, "messageId")?;
        let before_id = params.get("beforeId").and_then(|id| id.as_str());
        if !crate::store::id_is_path_safe(chat_id) {
            return Err(RpcError::BadParams("invalid chatId".into()));
        }
        let chat = self.runtime.chat(chat_id);
        let snapshot = {
            let mut queue = chat.queue.lock().unwrap_or_else(|e| e.into_inner());
            if chat.is_removed() {
                return Err(RpcError::Failed("chat was deleted".into()));
            }
            queue.reorder(message_id, before_id)?;
            queue.snapshot()
        };
        RpcReply::value(&snapshot)
    }
}

/// `UsageStats`'s only parameter; the value itself is validated against
/// the offered ranges (7 | 30 | 90) at dispatch.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UsageStatsParams {
    days: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueueCommandParams {
    chat_id: String,
    command: SessionCommandPayload,
}

#[cfg(test)]
mod rewind_tests {
    use super::*;

    #[tokio::test]
    async fn confirm_cancels_a_driver_before_its_admission_checkpoint() {
        let data = tempfile::tempdir().unwrap();
        let skills = tempfile::tempdir().unwrap();
        let engine = crate::LocalEngine::assemble(&crate::EngineConfig {
            data_dir: data.path().to_path_buf(),
            personal_skills_dir: Some(skills.path().to_path_buf()),
            stream_fn: None,
            search_backend_resolver: None,
            clock: None,
            exec_shell: None,
        })
        .unwrap();
        let chat = Arc::new(ChatRuntime::load(data.path(), "chat-1", "test-device"));
        assert!(chat.queue.lock().unwrap().idle());
        let execution = chat.execution.lock().await;
        let token = CancellationToken::new();
        *chat.cancel.lock().unwrap() = Some(token.clone());
        let service = engine.service.clone();
        let worker_chat = chat.clone();
        let confirm = tokio::spawn(async move {
            let (_execution, _hold) = service
                .execution_for_rewind(&worker_chat)
                .await
                .expect("the pre-admission driver settles when its lock releases");
        });

        tokio::time::timeout(std::time::Duration::from_secs(1), token.cancelled())
            .await
            .expect("an occupied execution cancels even while the queue is idle");
        drop(execution);
        tokio::time::timeout(std::time::Duration::from_secs(1), confirm)
            .await
            .expect("confirm acquires the released execution")
            .unwrap();
    }

    #[tokio::test]
    async fn confirm_refuses_an_unsettled_restart_record() {
        let data = tempfile::tempdir().unwrap();
        let skills = tempfile::tempdir().unwrap();
        let engine = crate::LocalEngine::assemble(&crate::EngineConfig {
            data_dir: data.path().to_path_buf(),
            personal_skills_dir: Some(skills.path().to_path_buf()),
            stream_fn: None,
            search_backend_resolver: None,
            clock: None,
            exec_shell: None,
        })
        .unwrap();
        let chat = Arc::new(ChatRuntime::load(data.path(), "chat-1", "test-device"));
        let request = RunRequest {
            prompt: "resume me".into(),
            provider: holt_proto::ProviderId("openai".into()),
            model: "openai/gpt-5.4".into(),
            reasoning: None,
            model_options: serde_json::Map::new(),
            cwd: "/tmp".into(),
            permission_mode: Default::default(),
            auto_approve: false,
            attachments: Vec::new(),
            worktree: None,
            workflow_requested: false,
        };
        {
            let mut queue = chat.queue.lock().unwrap();
            queue
                .enqueue(
                    request,
                    "m-resume".into(),
                    PendingKind::Ordinary,
                    None,
                    None,
                    false,
                )
                .unwrap();
            queue.start("m-resume", 1).unwrap();
        }

        let Err(error) = engine.service.execution_for_rewind(&chat).await else {
            panic!("an unsettled restart record must not enter the apply")
        };
        assert!(error.to_string().contains("let it resume"), "{error}");
        assert_eq!(
            chat.queue
                .lock()
                .unwrap()
                .snapshot()
                .active_message_id
                .as_deref(),
            Some("m-resume")
        );
    }
}
