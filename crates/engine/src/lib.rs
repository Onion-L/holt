//! holt-engine — the in-process backend for the desktop shell.
//!
//! - [`LocalEngine`] — the [`holt_rpc::RpcService`] the UI speaks to over the
//!   in-memory RPC transport: space/chat persistence, watch streams,
//!   provider discovery and credentials, folder browsing, and a
//!   single-agent LLM run loop over holt-core. Another backend can replace it
//!   behind the same trait: implement the methods in its `handle`, keep
//!   the reply shapes, and the whole UI keeps working.
//! - [`InstanceLock`] — single-instance guard on the data dir.
//! - module map: `agent` (run loop + runtime state), `rpc` (dispatch +
//!   handlers), `store` (JSON persistence), `history` (the per-chat
//!   model-facing History record, ADR-history-is-a-separate-persisted-record), `local_fs` (folder browsing),
//!   `path_search` (fuzzy workspace path search behind `SearchFiles`),
//!   `orchestration` (delegated-work task identity, its pure state
//!   transitions, the per-root-chat task collections' storage, legacy
//!   continuation eligibility, the reusable-context snapshot a
//!   continuation inherits, the supplement inbox, the per-root run
//!   driver, the task lifecycle — stop, continue, restart recovery,
//!   and the delete fence, the durable send-route record an ordinary
//!   main-chat send chooses once, dynamic-orchestration §3.1–§3.4,
//!   §3.6; its RPC surface dispatches under `rpc`, §3.8),
//!   `git` (the git2-backed branch/diff capability — the only git2 user),
//!   `skills` (the ADR-skills-referenced-in-place-from-standard-roots/0006 skill-root catalog), plus provider
//!   discovery and Holt-owned credential storage behind the RPC seam.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};

use holt_proto::{Chat, HOME_SPACE_ID, Space};
pub use holt_proto::{EngineInfo, WorkspaceScope};
use tokio::sync::watch;

#[cfg(test)]
extern crate self as holt_engine;
#[cfg(test)]
#[path = "../tests/all/common/mod.rs"]
mod test_rpc;

mod agent;
mod background;
mod checkpoints;
pub mod clock;
pub mod compaction;
pub mod credentials;
mod decode;
mod files;
mod gate;
mod git;
mod git_status_watch;
mod git_watch;
mod goal;
mod goal_settings;
mod history;
pub mod images;
pub mod instance_lock;
mod local_fs;
mod mcp;
mod mode_default;
mod model_adoption;
pub mod orchestration;
mod output_log;
mod path_search;
mod plan_mode;
mod provider_logos;
mod provider_mode;
pub mod provider_settings;
mod provider_store;
pub mod providers;
mod queue;
mod retry_events;
mod rewind;
mod routines;
mod rpc;
mod scheduler;
mod settings_record;
mod shell_env;
#[cfg(unix)]
mod shell_groups;
mod skill_settings;
mod skills;
mod store;
mod stream;
mod subagents;
mod terminals;
mod title_settings;
mod title_task;
mod tools;
mod trash;
mod turn_change_store;
mod turn_change_watch;
mod turn_changes;
mod turn_events;
mod turn_restore;
mod update;
mod update_platform;
mod usage;
mod usage_stats;
mod web_search_settings;
mod workflow;
mod workspace_watch;

use agent::AgentRuntime;
pub use clock::Clock;
use credentials::HoltCredentialStore;
pub use instance_lock::InstanceLock;
use provider_settings::ProviderSettingsStore;
use providers::ProviderAdapter;
use store::{load_chats, load_or_create_device_id, load_spaces};
pub use title_task::{title_system_prompt, title_user_message};
pub use tools::{SearchBackend, SearchHit, SearchResults};

/// Maps a configured search-backend id (the `web-search.json` record's
/// `backend`) to its mounted adapter. The engine's built-in table fills in
/// as the backend slices land; tests inject one through `EngineConfig` to
/// script the `web_search` tool end to end.
pub type SearchBackendResolver = Arc<dyn Fn(&str) -> Option<Arc<dyn SearchBackend>> + Send + Sync>;

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    /// A compare-and-swap on the live provider settings lost the race: the
    /// snapshot the caller planned its write against is no longer current.
    #[error("provider settings changed since this proposal was created")]
    SettingsChanged,
    #[error("{0}")]
    Other(String),
}

/// Configuration for the local backend.
#[derive(Clone)]
pub struct EngineConfig {
    /// Data directory (default `~/.holt`).
    pub data_dir: PathBuf,
    /// Overrides the personal skill root (`~/.agents/skills` by default) —
    /// the engine's own (`<data_dir>/skills`) and the project root (from
    /// each chat's cwd) are unaffected. Tests pin temp dirs here so the
    /// three-root catalog is fixture-driven.
    pub personal_skills_dir: Option<PathBuf>,
    /// Injectable provider stream function, set only by tests (like
    /// `personal_skills_dir`): when present, every agent request goes
    /// through it instead of the built-in provider transport, so
    /// integration tests script model replies and assert on the message
    /// lists the "model" receives. Production assembly leaves it unset.
    pub stream_fn: Option<holt_core::agent::types::StreamFn>,
    /// Injectable search-backend resolver, set only by tests (like
    /// `stream_fn`): when present, it stands in for the built-in adapter
    /// table when the engine resolves the configured backend at Turn
    /// admission. Production assembly leaves it unset.
    pub search_backend_resolver: Option<SearchBackendResolver>,
    /// Injectable wall clock, set only by tests (like `stream_fn`): a
    /// manual clock lets scheduling tests advance time. Production leaves
    /// it unset and the engine reads the system time.
    pub clock: Option<Clock>,
    /// Overrides the shell every agent command runs through. Unset in the
    /// app, where the user's login shell (passwd, then `$SHELL`) owns PATH
    /// and the profiles it assembles; the crash eval sets it to a wrapper
    /// that forwards each command into a task's container, so the model
    /// writes plain shell instead of a `docker exec` prefix on every call.
    pub exec_shell: Option<String>,
}

impl std::fmt::Debug for EngineConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The injected stream function and resolver are opaque closures;
        // their presence is the only fact worth printing.
        f.debug_struct("EngineConfig")
            .field("data_dir", &self.data_dir)
            .field("personal_skills_dir", &self.personal_skills_dir)
            .field("stream_fn", &self.stream_fn.as_ref().map(|_| "injected"))
            .field(
                "search_backend_resolver",
                &self.search_backend_resolver.as_ref().map(|_| "injected"),
            )
            .field("clock", &self.clock)
            .field("exec_shell", &self.exec_shell)
            .finish()
    }
}

/// The local backend. Serves the RPC method surface over the in-process
/// transport, including the agent loop, git capability, and skills catalog.
pub struct LocalEngine {
    service: EngineService,
    _instance_lock: InstanceLock,
}

/// Share execution services with queue workers without extending the public
/// engine's lifetime. Dropping LocalEngine stops workers before releasing its lock.
#[derive(Clone)]
struct EngineService {
    engine_info: EngineInfo,
    data_dir: PathBuf,
    spaces: Arc<RwLock<Vec<Space>>>,
    spaces_tx: watch::Sender<serde_json::Value>,
    runtime: Arc<AgentRuntime>,
    providers: Arc<ProviderAdapter>,
    git: git::Git,
    /// The `WatchCheckoutDiffs` hub — live checkout-diff awareness over the
    /// git-detected spaces.
    watch: Arc<git_watch::WatchHub>,
    /// Latest Turn baseline per chat (ADR-turn-change-sets-and-review): in-memory, dropped on
    /// restart. Also carries each Turn's frozen final change set; settled
    /// Turns persist through `turn_change_store`.
    turn_changes: Arc<turn_changes::TurnChanges>,
    /// The skills capability (ADR-skills-referenced-in-place-from-standard-roots/0006): root resolution and catalog
    /// assembly over the upstream loader.
    skills: skills::Skills,
    /// Engine-owned skill-advertisement settings: manual-only and disabled
    /// skills the system-prompt block must omit.
    skill_settings: skill_settings::SkillSettingsStore,
    /// Managed images (pasted screenshots) plus the bounded preview-read and
    /// cleanup surface behind `ReadImage`/`StageImage`/`ReleaseImage`.
    images: Arc<images::ImageStore>,
    /// Engine-owned title-task settings (ADR-automatic-titles-run-outside-pi-hooks).
    title_settings: title_settings::TitleSettingsStore,
    /// Engine-owned goal-verifier settings (ADR-goal-mode-verified-loop-at-turn-settle follow-up): the
    /// optional model the goal loop's verification pass rides.
    goal_settings: goal_settings::GoalSettingsStore,
    /// Engine-owned sticky permission-mode default (ADR-permission-modes-gate-mutations-no-os-sandbox): the mode new
    /// chats inherit; first launch defaults to confirm-changes.
    mode_default: mode_default::ModeDefaultStore,
    /// Engine-owned web-search settings (ADR-web-tools-full-text-ungated-pluggable-search): the user-chosen search
    /// backend record behind the `web_search` tool's mounting.
    web_search: web_search_settings::WebSearchStore,
    /// Test-injected backend resolver (`EngineConfig`); production resolves
    /// through the built-in adapter table (which the backend slices fill
    /// in).
    search_backend_resolver: Option<SearchBackendResolver>,
    /// The engine wall clock (`EngineConfig::clock`, else the system time).
    clock: Clock,
    /// Persisted Routines (ADR-routines-fire-in-process-and-coalesce-missed-fires) and their pushed watch value.
    routines: Arc<routines::Routines>,
    /// Stops the Routine scheduler task on shutdown.
    scheduler: tokio_util::sync::CancellationToken,
    terminals: Arc<terminals::Terminals>,
    /// The agent background process registry
    /// (ADR-background-processes-are-chat-owned) — the same registry the
    /// Turn's `spawn_background` tool writes and this surface reads.
    background: Arc<crate::background::BackgroundProcesses>,
    /// The Turn terminal event dispatcher (ADR-turn-completion-is-an-engine-owned-event): fire-and-forget
    /// fan-out of durably settled main-chat Turn outcomes.
    turn_events: turn_events::TurnEvents,
    updater: Arc<update::Updater>,
    /// Per-chat session-worktree preparation locks: a main Turn's
    /// admission and a side-chat task's directory preparation share one
    /// lock per chat, so the first materialization of a worktree happens
    /// once however many first uses race (dynamic-orchestration task 13).
    worktree_preparation: Arc<rpc::KeyedLocks>,
    /// Per-requestId task-creation locks: a create submitted twice under
    /// one id mints one task — the second caller waits and replays the
    /// first one's receipt (dynamic-orchestration task 13).
    task_create_locks: Arc<rpc::KeyedLocks>,
}

impl LocalEngine {
    /// Assemble the local backend against a data dir. Takes the instance lock and
    /// resolves a stable device id.
    pub fn assemble(config: &EngineConfig) -> Result<Self, EngineError> {
        std::fs::create_dir_all(&config.data_dir)?;
        let lock = InstanceLock::acquire(&config.data_dir)?;
        let device_id = load_or_create_device_id(&config.data_dir)?;
        let mut spaces = load_spaces(&config.data_dir)?;
        // Lazy checkout-identity backfill (ADR-git-hangs-off-spaces-no-repo-registry): git-detected spaces
        // persisted before this feature gain their canonical identity now.
        let backfilled = backfill_checkout_ids(&device_id, &mut spaces);
        // The Home space (ADR-home-space-for-project-less-chats) is engine-owned and always present.
        let home_ensured = ensure_home_space(&device_id, &config.data_dir, &mut spaces)?;
        if backfilled || home_ensured {
            store::persist_spaces(&config.data_dir, &spaces)?;
        }
        let spaces = Arc::new(RwLock::new(spaces));
        let spaces_value = {
            let spaces = spaces
                .read()
                .map_err(|_| EngineError::Other("spaces lock poisoned".into()))?;
            serde_json::to_value(&*spaces).map_err(|error| EngineError::Other(error.to_string()))?
        };
        let (spaces_tx, _) = watch::channel(spaces_value);
        // ADR-provider-mode-is-a-chat-mode retired the Settings setup chat (ADR-model-setup-scoped-chat-agent-never-applies): rows older
        // builds left behind are deleted with their records on startup.
        let mut chats = load_chats(&config.data_dir)?;
        // ADR-home-space-for-project-less-chats one-time adoption: chats minted before the Home space
        // (when the canvas allowed project-less `~`-cwd sessions) join it
        // now. A `~`/unset cwd moves into the Home folder; any other cwd
        // was an explicit pick and stays. Afterwards `space_id: None` is
        // unreachable.
        let home_path = home_space_path(&config.data_dir)
            .to_string_lossy()
            .into_owned();
        let mut adopted = false;
        for chat in &mut chats {
            if chat.space_id.is_none() {
                chat.space_id = Some(HOME_SPACE_ID.to_string());
                if chat.cwd.as_deref().is_none_or(|cwd| cwd == "~") {
                    chat.cwd = Some(home_path.clone());
                }
                adopted = true;
            }
        }
        if adopted {
            store::persist_chats(&config.data_dir, &chats)?;
        }
        // Lazy checkout-identity inheritance (ADR-one-checkout-identity-for-frames-spaces-and-chats): a chat minted while
        // its space carried no identity — the folder was not a repository
        // yet — takes the space's now, as a chat created there today would.
        let stamped = {
            let spaces = spaces
                .read()
                .map_err(|_| EngineError::Other("spaces lock poisoned".into()))?;
            let mut stamped = false;
            for chat in &mut chats {
                stamped |= inherit_checkout_id(chat, &spaces);
            }
            stamped
        };
        if stamped {
            store::persist_chats(&config.data_dir, &chats)?;
        }
        let retired: Vec<String> = chats
            .iter()
            .filter(|chat| {
                chat.config
                    .as_ref()
                    .is_some_and(|config| config.scope == holt_proto::ChatScope::ModelSetup)
            })
            .map(|chat| chat.id.clone())
            .collect();
        if !retired.is_empty() {
            chats.retain(|chat| !retired.contains(&chat.id));
            store::persist_chats(&config.data_dir, &chats)?;
        }
        // Goal-mode reconciliation (ADR-goal-mode-verified-loop-at-turn-settle): an active goal whose queue
        // holds no continuation can never run again — continuations are
        // born only at a Turn settle — so it opens paused.
        if crate::goal::reconcile_on_boot(&config.data_dir, &mut chats) {
            store::persist_chats(&config.data_dir, &chats)?;
        }
        let runtime = Arc::new(AgentRuntime::new(
            device_id.clone(),
            WorkspaceScope::Local,
            config.data_dir.clone(),
            chats,
            config.stream_fn.clone(),
            crate::mcp::McpPool::load(&config.data_dir)?
                .with_clock(config.clock.clone().unwrap_or_default()),
            config.exec_shell.clone(),
        ));
        let background = crate::background::BackgroundProcesses::new();
        let _ = runtime.background.set(background.clone());
        for chat_id in &retired {
            runtime.remove_chat(chat_id);
        }
        let credentials = Arc::new(HoltCredentialStore::load(&config.data_dir)?);
        // The provider store is read once per boot: the file is written when
        // missing and when an upgrade replaces a boot snapshot, then overlaid
        // on the compiled catalog. Provider listing, model listing,
        // resolution, and the request path all answer from the merge, so a
        // file edit needs a restart. The settings load reads it too: a stored
        // definition shadowing a catalog id is dropped before it can grant
        // the plaintext-http allowance on the way in.
        let catalog = provider_store::load(&config.data_dir);
        let provider_settings = Arc::new(ProviderSettingsStore::load(&config.data_dir, &catalog)?);
        let providers = Arc::new(ProviderAdapter::new(
            credentials,
            provider_settings,
            catalog,
        ));
        let git = git::Git::new();
        let skills = skills::Skills::new(&config.data_dir, config.personal_skills_dir.as_deref());
        let skill_settings = skill_settings::load(&config.data_dir)?;
        let title_settings = title_settings::load(&config.data_dir)?;
        let goal_settings = goal_settings::load(&config.data_dir)?;
        let mode_default = mode_default::ModeDefaultStore::load(&config.data_dir)?;
        let web_search = web_search_settings::WebSearchStore::load(&config.data_dir)?;
        let routines = Arc::new(routines::Routines::load(
            &config.data_dir,
            config.clock.clone().unwrap_or_default(),
        )?);
        let _ = runtime.routines.set(routines.clone());
        runtime.set_skill_settings(skill_settings.clone());
        let watch = Arc::new(git_watch::WatchHub::new(
            git.clone(),
            device_id.clone(),
            spaces.clone(),
            spaces_tx.subscribe(),
        ));
        let engine = Self {
            service: EngineService {
                engine_info: EngineInfo {
                    device_id,
                    workspace_scope: WorkspaceScope::Local,
                },
                data_dir: config.data_dir.clone(),
                spaces,
                spaces_tx,
                runtime,
                providers,
                git,
                watch,
                turn_changes: Arc::new(turn_changes::TurnChanges::new()),
                skills,
                skill_settings,
                images: images::assemble(&config.data_dir),
                title_settings,
                goal_settings,
                mode_default,
                web_search,
                search_backend_resolver: config.search_backend_resolver.clone(),
                clock: config.clock.clone().unwrap_or_default(),
                routines,
                scheduler: tokio_util::sync::CancellationToken::new(),
                terminals: Arc::new(terminals::Terminals::default()),
                background,
                turn_events: turn_events::TurnEvents::new(),
                updater: update::Updater::new(),
                worktree_preparation: Arc::new(rpc::KeyedLocks::default()),
                task_create_locks: Arc::new(rpc::KeyedLocks::default()),
            },
            _instance_lock: lock,
        };
        engine.service.spawn_scheduler();
        engine.service.spawn_workflow_delivery();
        // Orphaned shell groups die before any Turn resumes into their
        // workspace (ADR-turns-resume-from-an-intent-journal). Unix only:
        // Windows spawns carry no process-group bookkeeping yet.
        #[cfg(unix)]
        shell_groups::reap(&shell_groups::registry_dir(&config.data_dir));
        engine.service.resume_cut_turns();
        Ok(engine)
    }

    /// Block until the boot-time image reconciliation finishes. It runs in
    /// the background so assembly never waits on it; tests that assert on
    /// reclaimed files wait here first.
    pub fn wait_image_reconciliation(&self) {
        self.service.images.wait_reconciled();
    }

    pub fn engine_info(&self) -> &EngineInfo {
        &self.service.engine_info
    }

    pub fn shutdown(&self) {
        self.service.scheduler.cancel();
        self.service.runtime.shutdown();
        self.service.terminals.close_all(true);
        self.service.background.close_all(true);
    }
}

impl Drop for LocalEngine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// The Home space folder (ADR-home-space-for-project-less-chats): `<data_dir>/workspace/default`.
pub(crate) fn home_space_path(data_dir: &Path) -> PathBuf {
    data_dir.join("workspace").join("default")
}

/// A Home chat's own working directory (ADR-home-space-for-project-less-chats,
/// amended): `<data_dir>/workspace/<chatId>`, created on demand. The shared
/// `default` folder above stays the Home SPACE's path — chats minted before
/// the amendment keep working there, so their files never move.
pub(crate) fn home_chat_path(data_dir: &Path, chat_id: &str) -> PathBuf {
    data_dir.join("workspace").join(chat_id)
}

/// Register (or repair) the Home space row and create its folder. Returns
/// whether the registry changed and must be persisted. Idempotent: an
/// existing row only picks up a moved data dir or refreshed git stamps.
fn ensure_home_space(
    device_id: &str,
    data_dir: &Path,
    spaces: &mut Vec<Space>,
) -> Result<bool, EngineError> {
    let path = home_space_path(data_dir);
    std::fs::create_dir_all(&path)?;
    let git_dir = git::discover_git_dir(&path);
    let checkout_id = git_dir
        .as_ref()
        .map(|git_dir| git::checkout_identity(device_id, git_dir));
    let path = path.to_string_lossy().into_owned();
    if let Some(row) = spaces.iter_mut().find(|space| space.id == HOME_SPACE_ID) {
        let mut changed = false;
        // The data dir may have moved (HOLT_DATA_DIR): the row follows it.
        if row.path != path {
            row.path = path;
            changed = true;
        }
        if row.device_id != device_id {
            row.device_id = device_id.to_string();
            changed = true;
        }
        if row.git_detected != git_dir.is_some() || row.checkout_id != checkout_id {
            row.git_detected = git_dir.is_some();
            row.checkout_id = checkout_id;
            changed = true;
        }
        return Ok(changed);
    }
    spaces.push(Space {
        id: HOME_SPACE_ID.to_string(),
        device_id: device_id.to_string(),
        path,
        name: Some("Home".to_string()),
        git_detected: git_dir.is_some(),
        git_checked_at: None,
        checkout_id,
        created_at: chrono::Utc::now(),
    });
    Ok(true)
}

/// Stamp git-detected spaces that predate checkout identities with their
/// canonical id (ADR-git-hangs-off-spaces-no-repo-registry). Returns whether anything changed.
fn backfill_checkout_ids(device_id: &str, spaces: &mut [Space]) -> bool {
    let mut changed = false;
    for space in spaces {
        if space.git_detected && space.checkout_id.is_none() {
            space.checkout_id = git::discover_git_dir(Path::new(&space.path))
                .map(|git_dir| git::checkout_identity(device_id, &git_dir));
            changed |= space.checkout_id.is_some();
        }
    }
    changed
}

/// Give a chat that carries no checkout identity its space's — the row a
/// chat created in that space today would have
/// (ADR-one-checkout-identity-for-frames-spaces-and-chats). A chat that has
/// one keeps it: a session-worktree chat's is the worktree's own. Returns
/// whether the row changed.
pub(crate) fn inherit_checkout_id(chat: &mut Chat, spaces: &[Space]) -> bool {
    if chat.checkout_id.is_some() {
        return false;
    }
    let Some(checkout_id) = chat
        .space_id
        .as_deref()
        .and_then(|space_id| spaces.iter().find(|space| space.id == space_id))
        .and_then(|space| space.checkout_id.clone())
    else {
        return false;
    };
    chat.checkout_id = Some(checkout_id);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use holt_proto::Chat;
    use holt_rpc::{RpcReply, RpcService, methods};

    fn space_ids(frame: &serde_json::Value) -> Vec<&str> {
        frame
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn device_id_is_stable_across_assembles() {
        let dir = tempfile::tempdir().unwrap();
        let config = EngineConfig {
            data_dir: dir.path().to_path_buf(),
            personal_skills_dir: None,
            stream_fn: None,
            search_backend_resolver: None,
            clock: None,
            exec_shell: None,
        };
        let first = LocalEngine::assemble(&config).unwrap();
        let id = first.engine_info().device_id.clone();
        // The lock dies with the engine; a fresh assemble reads the same id.
        drop(first);
        let second = LocalEngine::assemble(&config).unwrap();
        assert_eq!(second.engine_info().device_id, id);
    }

    fn config_for(data_dir: &Path) -> EngineConfig {
        EngineConfig {
            data_dir: data_dir.to_path_buf(),
            personal_skills_dir: None,
            stream_fn: None,
            search_backend_resolver: None,
            clock: None,
            exec_shell: None,
        }
    }

    /// The Home space (ADR-home-space-for-project-less-chats): registered and on disk at every boot,
    /// idempotently — a re-assemble neither duplicates the row nor touches
    /// the folder.
    #[test]
    fn home_space_is_ensured_at_boot() {
        let dir = tempfile::tempdir().unwrap();
        let engine = LocalEngine::assemble(&config_for(dir.path())).unwrap();
        let spaces = engine.service.spaces.read().unwrap();
        let home = spaces
            .iter()
            .find(|space| space.id == HOME_SPACE_ID)
            .expect("home row");
        let expected = home_space_path(dir.path());
        assert_eq!(home.path, expected.to_string_lossy());
        assert_eq!(home.name.as_deref(), Some("Home"));
        assert!(expected.is_dir());
        drop(spaces);
        drop(engine);

        // Re-assemble: the row is repaired in place, never re-minted.
        let engine = LocalEngine::assemble(&config_for(dir.path())).unwrap();
        assert_eq!(
            engine
                .service
                .spaces
                .read()
                .unwrap()
                .iter()
                .filter(|space| space.id == HOME_SPACE_ID)
                .count(),
            1
        );
    }

    /// ADR-home-space-for-project-less-chats adoption: legacy spaceless chats join the Home space at
    /// boot; a `~`/unset cwd moves into the Home folder while an explicit
    /// cwd is preserved.
    #[test]
    fn boot_adopts_spaceless_chats_into_home() {
        let dir = tempfile::tempdir().unwrap();
        let home = home_space_path(dir.path()).to_string_lossy().into_owned();
        let legacy = vec![Chat {
            id: "tilde".into(),
            device_id: "d".into(),
            cwd: Some("~".into()),
            space_id: None,
            ..test_chat("tilde")
        }];
        crate::store::persist_chats(dir.path(), &legacy).unwrap();

        let engine = LocalEngine::assemble(&config_for(dir.path())).unwrap();
        let chats = engine.service.runtime.chats.read().unwrap().clone();
        let row = chats.iter().find(|chat| chat.id == "tilde").unwrap();
        assert_eq!(row.space_id.as_deref(), Some(HOME_SPACE_ID));
        assert_eq!(row.cwd.as_deref(), Some(home.as_str()));
        drop(engine);

        // Already-adopted rows are untouched; an explicit cwd survives.
        let mut explicit = legacy;
        explicit[0].cwd = Some("/tmp/explicit".into());
        crate::store::persist_chats(dir.path(), &explicit).unwrap();
        let engine = LocalEngine::assemble(&config_for(dir.path())).unwrap();
        let chats = engine.service.runtime.chats.read().unwrap().clone();
        let row = chats.iter().find(|chat| chat.id == "tilde").unwrap();
        assert_eq!(row.cwd.as_deref(), Some("/tmp/explicit"));
    }

    fn test_chat(id: &str) -> Chat {
        Chat {
            id: id.to_string(),
            device_id: "d".into(),
            title: None,
            title_source: holt_proto::TitleSource::Automatic,
            title_task_started: false,
            archived: false,
            pinned: false,
            cwd: None,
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
            provider_mode: false,
            worktree: None,
            routine_run: None,
            goal: None,
        }
    }

    /// The Home row is engine-owned: registry mutates refuse it.
    #[tokio::test]
    async fn home_space_rejects_registry_mutates() {
        let dir = tempfile::tempdir().unwrap();
        let engine = LocalEngine::assemble(&config_for(dir.path())).unwrap();
        for params in [
            serde_json::json!({ "op": "renameSpace", "spaceId": HOME_SPACE_ID, "name": "X" }),
            serde_json::json!({ "op": "deleteSpace", "spaceId": HOME_SPACE_ID }),
            serde_json::json!({
                "op": "createSpace",
                "spaceId": HOME_SPACE_ID,
                "deviceId": engine.engine_info().device_id,
                "path": "/tmp/fake-home",
                "gitDetected": false,
            }),
        ] {
            let Err(error) = engine.handle(methods::MUTATE, params).await else {
                panic!("mutate unexpectedly succeeded");
            };
            assert!(error.to_string().contains("Home"), "{error}");
        }
    }

    #[tokio::test]
    async fn create_chat_without_space_uses_home() {
        let dir = tempfile::tempdir().unwrap();
        let engine = LocalEngine::assemble(&config_for(dir.path())).unwrap();
        engine
            .handle(
                methods::MUTATE,
                serde_json::json!({ "op": "createChat", "chatId": "chat-home" }),
            )
            .await
            .unwrap();

        let chats = engine.service.runtime.chats.read().unwrap();
        let chat = chats.iter().find(|chat| chat.id == "chat-home").unwrap();
        assert_eq!(chat.space_id.as_deref(), Some(HOME_SPACE_ID));
        // Its own folder, not the Home space's shared one — and on disk.
        let own = home_chat_path(dir.path(), "chat-home");
        assert_eq!(chat.cwd.as_deref(), Some(own.to_string_lossy().as_ref()));
        assert!(own.is_dir());
    }

    #[tokio::test]
    async fn home_git_status_refreshes_space_metadata() {
        use futures::StreamExt;

        let dir = tempfile::tempdir().unwrap();
        let engine = LocalEngine::assemble(&config_for(dir.path())).unwrap();
        let home = home_space_path(dir.path());
        git2::Repository::init(&home).unwrap();

        let RpcReply::Stream(mut status) = engine
            .handle(
                methods::WATCH_WORKSPACE_GIT_STATUS,
                serde_json::json!({ "spaceId": HOME_SPACE_ID }),
            )
            .await
            .unwrap()
        else {
            panic!("WatchWorkspaceGitStatus did not return a stream");
        };
        let snapshot = status.next().await.unwrap();
        // Addressed spelling (`C:/…`, never Windows's `\\?\C:\…`): the same
        // vocabulary the sidebar's row paths use, which is what makes its
        // prefix strip work on every platform.
        let workdir = snapshot["workdir"].as_str().unwrap();
        assert_eq!(
            workdir,
            crate::tools::addressed_canonical(&home.canonicalize().unwrap())
        );
        assert!(!workdir.contains('\\'), "{workdir}");
        assert!(!workdir.starts_with("//?/"), "{workdir}");

        let spaces = engine.service.spaces.read().unwrap();
        let home = spaces
            .iter()
            .find(|space| space.id == HOME_SPACE_ID)
            .unwrap();
        assert!(home.git_detected);
        assert!(home.checkout_id.is_some());
    }

    #[test]
    fn second_engine_on_one_data_dir_fails() {
        let dir = tempfile::tempdir().unwrap();
        let config = EngineConfig {
            data_dir: dir.path().to_path_buf(),
            personal_skills_dir: None,
            stream_fn: None,
            search_backend_resolver: None,
            clock: None,
            exec_shell: None,
        };
        let _first = LocalEngine::assemble(&config).unwrap();
        assert!(LocalEngine::assemble(&config).is_err());
    }

    #[test]
    fn provider_store_template_appears_on_boot() {
        let dir = tempfile::tempdir().unwrap();
        let config = EngineConfig {
            data_dir: dir.path().to_path_buf(),
            personal_skills_dir: None,
            stream_fn: None,
            search_backend_resolver: None,
            clock: None,
            exec_shell: None,
        };
        let engine = LocalEngine::assemble(&config).unwrap();
        let store: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("provider-store.json")).unwrap())
                .unwrap();
        // The template overrides nothing, so nothing in it can shadow a
        // later catalog.
        assert_eq!(store, serde_json::json!({ "version": 1, "providers": [] }));
        drop(engine);
    }

    #[test]
    fn provider_store_existing_file_survives_restarts_byte_identical() {
        let dir = tempfile::tempdir().unwrap();
        let config = EngineConfig {
            data_dir: dir.path().to_path_buf(),
            personal_skills_dir: None,
            stream_fn: None,
            search_backend_resolver: None,
            clock: None,
            exec_shell: None,
        };
        let engine = LocalEngine::assemble(&config).unwrap();
        drop(engine);

        // A user edit is the file's content now: assembly reads it and never
        // rewrites it, across any number of restarts. The entry is a whole
        // record, as the file's schema requires.
        let path = dir.path().join("provider-store.json");
        let mut gpt = serde_json::to_value(
            holt_core::ai::providers::builtin::get_builtin_model("openai", "gpt-5.4").unwrap(),
        )
        .unwrap();
        gpt["contextWindow"] = 123_456.into();
        let store = serde_json::json!({
            "version": 1,
            "providers": [{
                "id": "openai",
                "baseUrl": "https://user-edited.example/v1",
                "models": [gpt],
            }],
        });
        std::fs::write(&path, serde_json::to_vec_pretty(&store).unwrap()).unwrap();
        let edited = std::fs::read(&path).unwrap();

        for _ in 0..2 {
            let engine = LocalEngine::assemble(&config).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), edited);
            // The edit is live in the merged catalog the engine answers from.
            assert_eq!(
                engine
                    .service
                    .providers
                    .resolve_model("openai", "openai/gpt-5.4")
                    .unwrap()
                    .context_window,
                123_456
            );
            drop(engine);
        }
    }

    #[test]
    fn provider_store_unparsable_file_is_ignored_but_boots() {
        let dir = tempfile::tempdir().unwrap();
        let config = EngineConfig {
            data_dir: dir.path().to_path_buf(),
            personal_skills_dir: None,
            stream_fn: None,
            search_backend_resolver: None,
            clock: None,
            exec_shell: None,
        };
        let path = dir.path().join("provider-store.json");
        std::fs::write(&path, b"{broken").unwrap();

        // The unparsable file is the user's: ignored for the catalog, never
        // rewritten, and no boot gate.
        let engine = LocalEngine::assemble(&config).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"{broken");
        assert!(!engine.service.providers.context_windows().is_empty());
        drop(engine);
    }

    #[test]
    fn provider_store_write_failure_does_not_fail_boot() {
        let dir = tempfile::tempdir().unwrap();
        let config = EngineConfig {
            data_dir: dir.path().to_path_buf(),
            personal_skills_dir: None,
            stream_fn: None,
            search_backend_resolver: None,
            clock: None,
            exec_shell: None,
        };
        // A directory at the destination is unreadable as a store: the load
        // falls back to the compiled catalog while the rest of the data dir
        // stays writable.
        let path = dir.path().join("provider-store.json");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("occupied"), b"x").unwrap();

        let engine = LocalEngine::assemble(&config).unwrap();
        assert!(path.is_dir());
        assert!(dir.path().join("device-id").is_file());
        assert!(!engine.service.providers.context_windows().is_empty());
        drop(engine);
    }

    #[tokio::test]
    async fn create_space_updates_watch_and_survives_restart() {
        use futures::StreamExt;

        let dir = tempfile::tempdir().unwrap();
        let config = EngineConfig {
            data_dir: dir.path().to_path_buf(),
            personal_skills_dir: None,
            stream_fn: None,
            search_backend_resolver: None,
            clock: None,
            exec_shell: None,
        };
        let engine = LocalEngine::assemble(&config).unwrap();
        let RpcReply::Stream(mut spaces) = engine
            .handle(methods::WATCH_SPACES, serde_json::json!({}))
            .await
            .unwrap()
        else {
            panic!("WatchSpaces did not return a stream");
        };
        assert_eq!(space_ids(&spaces.next().await.unwrap()), ["home"]);

        engine
            .handle(
                methods::MUTATE,
                serde_json::json!({
                    "op": "createSpace",
                    "spaceId": "space-1",
                    "deviceId": engine.engine_info().device_id,
                    "path": "/tmp/project",
                    "gitDetected": true,
                }),
            )
            .await
            .unwrap();

        let update = spaces.next().await.unwrap();
        let space_1 = update
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == "space-1")
            .cloned()
            .unwrap();
        assert_eq!(space_1["path"], "/tmp/project");
        drop(spaces);
        drop(engine);

        let engine = LocalEngine::assemble(&config).unwrap();
        let RpcReply::Stream(mut spaces) = engine
            .handle(methods::WATCH_SPACES, serde_json::json!({}))
            .await
            .unwrap()
        else {
            panic!("WatchSpaces did not return a stream");
        };
        let restored = spaces.next().await.unwrap();
        assert_eq!(space_ids(&restored), ["home", "space-1"]);
    }

    #[tokio::test]
    async fn delete_space_cascades_chats_and_survives_restart() {
        use futures::StreamExt;

        let dir = tempfile::tempdir().unwrap();
        let config = EngineConfig {
            data_dir: dir.path().to_path_buf(),
            personal_skills_dir: None,
            stream_fn: None,
            search_backend_resolver: None,
            clock: None,
            exec_shell: None,
        };
        let engine = LocalEngine::assemble(&config).unwrap();
        let RpcReply::Stream(mut spaces) = engine
            .handle(methods::WATCH_SPACES, serde_json::json!({}))
            .await
            .unwrap()
        else {
            panic!("WatchSpaces did not return a stream");
        };
        assert_eq!(space_ids(&spaces.next().await.unwrap()), ["home"]);
        let RpcReply::Stream(mut chats) = engine
            .handle(methods::WATCH_CHATS, serde_json::json!({}))
            .await
            .unwrap()
        else {
            panic!("WatchChats did not return a stream");
        };
        assert_eq!(chats.next().await.unwrap(), serde_json::json!([]));

        for space_id in ["space-1", "space-2"] {
            engine
                .handle(
                    methods::MUTATE,
                    serde_json::json!({
                        "op": "createSpace",
                        "spaceId": space_id,
                        "deviceId": engine.engine_info().device_id,
                        "path": format!("/tmp/{space_id}"),
                        "gitDetected": false,
                    }),
                )
                .await
                .unwrap();
            spaces.next().await.unwrap();
        }
        for (chat_id, space_ref) in [
            ("chat-in-space", Some("space-1")),
            ("chat-standalone", None),
        ] {
            engine
                .handle(
                    methods::MUTATE,
                    serde_json::json!({
                        "op": "createChat",
                        "chatId": chat_id,
                        "deviceId": engine.engine_info().device_id,
                        "spaceId": space_ref,
                    }),
                )
                .await
                .unwrap();
            chats.next().await.unwrap();
        }

        engine
            .handle(
                methods::MUTATE,
                serde_json::json!({ "op": "deleteSpace", "spaceId": "space-1" }),
            )
            .await
            .unwrap();

        let spaces_update = spaces.next().await.unwrap();
        assert_eq!(space_ids(&spaces_update), ["home", "space-2"]);
        let chats_update = chats.next().await.unwrap();
        assert_eq!(chats_update.as_array().unwrap().len(), 1);
        assert_eq!(chats_update[0]["id"], "chat-standalone");
        drop(spaces);
        drop(chats);
        drop(engine);

        let engine = LocalEngine::assemble(&config).unwrap();
        let RpcReply::Stream(mut spaces) = engine
            .handle(methods::WATCH_SPACES, serde_json::json!({}))
            .await
            .unwrap()
        else {
            panic!("WatchSpaces did not return a stream");
        };
        let restored = spaces.next().await.unwrap();
        assert_eq!(space_ids(&restored), ["home", "space-2"]);
        let RpcReply::Stream(mut chats) = engine
            .handle(methods::WATCH_CHATS, serde_json::json!({}))
            .await
            .unwrap()
        else {
            panic!("WatchChats did not return a stream");
        };
        let restored_chats = chats.next().await.unwrap();
        assert_eq!(restored_chats.as_array().unwrap().len(), 1);
        assert_eq!(restored_chats[0]["id"], "chat-standalone");
    }

    #[tokio::test]
    async fn rename_space_updates_watch_and_survives_restart() {
        use futures::StreamExt;

        let dir = tempfile::tempdir().unwrap();
        let config = EngineConfig {
            data_dir: dir.path().to_path_buf(),
            personal_skills_dir: None,
            stream_fn: None,
            search_backend_resolver: None,
            clock: None,
            exec_shell: None,
        };
        let engine = LocalEngine::assemble(&config).unwrap();
        let RpcReply::Stream(mut spaces) = engine
            .handle(methods::WATCH_SPACES, serde_json::json!({}))
            .await
            .unwrap()
        else {
            panic!("WatchSpaces did not return a stream");
        };
        assert_eq!(space_ids(&spaces.next().await.unwrap()), ["home"]);

        engine
            .handle(
                methods::MUTATE,
                serde_json::json!({
                    "op": "createSpace",
                    "spaceId": "space-1",
                    "deviceId": engine.engine_info().device_id,
                    "path": "/tmp/project",
                    "gitDetected": false,
                }),
            )
            .await
            .unwrap();
        spaces.next().await.unwrap();

        // Unknown id: ok, idempotent no-op — and no watch frame.
        engine
            .handle(
                methods::MUTATE,
                serde_json::json!({ "op": "renameSpace", "spaceId": "unknown", "name": "X" }),
            )
            .await
            .unwrap();
        engine
            .handle(
                methods::MUTATE,
                serde_json::json!({
                    "op": "renameSpace",
                    "spaceId": "space-1",
                    "name": "Legal Notes",
                }),
            )
            .await
            .unwrap();

        let update = spaces.next().await.unwrap();
        let renamed = update
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == "space-1")
            .cloned()
            .unwrap();
        assert_eq!(renamed["name"], "Legal Notes");
        drop(spaces);
        drop(engine);

        let engine = LocalEngine::assemble(&config).unwrap();
        let RpcReply::Stream(mut spaces) = engine
            .handle(methods::WATCH_SPACES, serde_json::json!({}))
            .await
            .unwrap()
        else {
            panic!("WatchSpaces did not return a stream");
        };
        let restored = spaces.next().await.unwrap();
        let restored_renamed = restored
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == "space-1")
            .cloned()
            .unwrap();
        assert_eq!(restored_renamed["name"], "Legal Notes");
    }

    #[test]
    fn provider_catalog_uses_provider_qualified_model_ids() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(HoltCredentialStore::load(dir.path()).unwrap());
        let catalog = provider_store::load(dir.path());
        let settings = Arc::new(ProviderSettingsStore::load(dir.path(), &catalog).unwrap());
        let adapter = ProviderAdapter::new(store, settings, catalog);
        let models = adapter.models_for("openai");
        assert!(!models.is_empty());
        assert!(models.iter().all(|model| model.id.contains('/')));
        assert!(models.iter().any(|model| model.id == "openai/gpt-5.4"));
        // Builtin rows carry the catalog's real window — the occupancy
        // denominator the status line divides by.
        let builtin = models.iter().find(|m| m.id == "openai/gpt-5.4").unwrap();
        assert!(!builtin.custom);
        assert!(builtin.context_window.is_some_and(|window| window > 0));
    }

    #[tokio::test]
    async fn custom_provider_model_is_listed_resolved_and_persisted() {
        let dir = tempfile::tempdir().unwrap();
        // Bare custom models arrive through legacy provider-settings.json
        // files — their add RPC is gone.
        std::fs::write(
            dir.path().join("provider-settings.json"),
            serde_json::to_vec(&serde_json::json!({
                "customModels": { "openai": ["gpt-private-2026-09-01"] }
            }))
            .unwrap(),
        )
        .unwrap();
        let config = EngineConfig {
            data_dir: dir.path().into(),
            personal_skills_dir: None,
            stream_fn: None,
            search_backend_resolver: None,
            clock: None,
            exec_shell: None,
        };
        let engine = LocalEngine::assemble(&config).unwrap();

        let custom_id = "openai/gpt-private-2026-09-01";
        let RpcReply::Value(models) = engine
            .handle(
                methods::LIST_MODELS,
                serde_json::json!({"providerId": "openai"}),
            )
            .await
            .unwrap()
        else {
            panic!()
        };
        assert!(models.as_array().unwrap().iter().any(|model| {
            model["id"] == custom_id && model["label"] == "gpt-private-2026-09-01"
        }));
        // The custom row inherits a builtin template whose window is a guess —
        // it must reach the wire as null, never as a number.
        let rows = models.as_array().unwrap();
        let custom = rows.iter().find(|row| row["id"] == custom_id).unwrap();
        assert_eq!(custom["custom"], true);
        assert!(custom["contextWindow"].is_null(), "{custom}");
        let builtin = rows
            .iter()
            .find(|row| row["id"] == "openai/gpt-5.4")
            .unwrap();
        assert!(builtin["contextWindow"].as_u64().is_some_and(|w| w > 0));
        assert_eq!(
            engine
                .service
                .providers
                .resolve_model("openai", custom_id)
                .unwrap()
                .id,
            "gpt-private-2026-09-01"
        );
        drop(engine);

        let restored = LocalEngine::assemble(&config).unwrap();
        assert!(
            restored
                .service
                .providers
                .models_for("openai")
                .iter()
                .any(|model| model.id == custom_id)
        );
    }

    #[tokio::test]
    async fn provider_credential_rpc_keeps_secrets_out_of_catalogs() {
        let dir = tempfile::tempdir().unwrap();
        let engine = LocalEngine::assemble(&EngineConfig {
            data_dir: dir.path().into(),
            personal_skills_dir: None,
            stream_fn: None,
            search_backend_resolver: None,
            clock: None,
            exec_shell: None,
        })
        .unwrap();
        engine
            .handle(
                methods::SAVE_PROVIDER_KEY,
                serde_json::json!({
                    "providerId": "openai",
                    "key": "rpc-test-secret"
                }),
            )
            .await
            .unwrap();

        let RpcReply::Value(providers) = engine
            .handle(methods::LIST_PROVIDERS, serde_json::json!({}))
            .await
            .unwrap()
        else {
            panic!()
        };
        assert!(!providers.to_string().contains("rpc-test-secret"));
        assert!(
            providers
                .as_array()
                .unwrap()
                .iter()
                .any(|provider| provider["id"] == "openai" && provider["configured"] == true)
        );

        let RpcReply::Value(models) = engine
            .handle(
                methods::LIST_MODELS,
                serde_json::json!({"providerId": "openai"}),
            )
            .await
            .unwrap()
        else {
            panic!()
        };
        assert!(
            models
                .as_array()
                .unwrap()
                .iter()
                .all(|model| model["provider"] == "openai"
                    && model["id"].as_str().unwrap().starts_with("openai/"))
        );
        assert!(!models.to_string().contains("rpc-test-secret"));

        let RpcReply::Value(revealed) = engine
            .handle(
                methods::REVEAL_PROVIDER_KEY,
                serde_json::json!({"providerId": "openai"}),
            )
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(revealed["key"], "rpc-test-secret");
        engine
            .handle(
                methods::REMOVE_PROVIDER_KEY,
                serde_json::json!({"providerId": "openai"}),
            )
            .await
            .unwrap();
        let RpcReply::Value(providers) = engine
            .handle(methods::LIST_PROVIDERS, serde_json::json!({}))
            .await
            .unwrap()
        else {
            panic!()
        };
        assert!(
            providers
                .as_array()
                .unwrap()
                .iter()
                .any(|provider| provider["id"] == "openai" && provider["configured"] == false)
        );
    }

    #[tokio::test]
    async fn provider_catalog_groups_variants_by_organization() {
        let dir = tempfile::tempdir().unwrap();
        let engine = LocalEngine::assemble(&EngineConfig {
            data_dir: dir.path().into(),
            personal_skills_dir: None,
            stream_fn: None,
            search_backend_resolver: None,
            clock: None,
            exec_shell: None,
        })
        .unwrap();
        engine
            .handle(
                methods::SAVE_PROVIDER_KEY,
                serde_json::json!({"providerId": "minimax-cn", "key": "secret"}),
            )
            .await
            .unwrap();

        let RpcReply::Value(providers) = engine
            .handle(methods::LIST_PROVIDERS, serde_json::json!({}))
            .await
            .unwrap()
        else {
            panic!()
        };
        assert!(
            !providers.to_string().contains("secret"),
            "catalog leaks credentials"
        );
        let providers = providers.as_array().unwrap();
        let minimax = providers
            .iter()
            .find(|row| row["id"] == "minimax")
            .expect("minimax organization row missing");
        assert_eq!(minimax["configured"], true);
        let variants: Vec<&str> = minimax["variants"]
            .as_array()
            .unwrap()
            .iter()
            .map(|variant| variant["id"].as_str().unwrap())
            .collect();
        assert_eq!(variants, ["minimax", "minimax-cn"]);
        assert!(
            minimax["variants"]
                .as_array()
                .unwrap()
                .iter()
                .any(|variant| variant["id"] == "minimax-cn" && variant["configured"] == true)
        );
        assert!(
            minimax["variants"]
                .as_array()
                .unwrap()
                .iter()
                .any(|variant| variant["id"] == "minimax" && variant["configured"] == false)
        );
    }

    #[tokio::test]
    async fn run_against_unconfigured_variant_remains_pending() {
        let dir = tempfile::tempdir().unwrap();
        let config = EngineConfig {
            data_dir: dir.path().into(),
            personal_skills_dir: None,
            stream_fn: None,
            search_backend_resolver: None,
            clock: None,
            exec_shell: None,
        };
        let engine = LocalEngine::assemble(&config).unwrap();
        engine
            .handle(
                methods::SAVE_PROVIDER_KEY,
                serde_json::json!({"providerId": "minimax-cn", "key": "secret"}),
            )
            .await
            .unwrap();

        let run = |provider: &'static str| {
            serde_json::json!({
                "chatId": "chat-1",
                "command": {
                    "kind": "run",
                    "messageId": "message-1",
                    "request": {
                        "prompt": "hello",
                        "provider": provider,
                        "model": format!("{provider}/MiniMax-M2"),
                        "reasoning": null,
                        "modelOptions": {},
                        "cwd": dir.path(),
                        "sandbox": "workspace-write"
                    }
                }
            })
        };
        // Sibling variant configured; the international one has no key.
        engine
            .handle(methods::QUEUE_COMMAND, run("minimax"))
            .await
            .unwrap();
        let chat = engine.service.runtime.chat("chat-1");
        let mut watch = chat.queue.lock().unwrap().tx.subscribe();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if watch.borrow()["paused"] == true {
                    break;
                }
                watch.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert!(
            watch.borrow()["pending"][0]["error"]
                .as_str()
                .unwrap()
                .contains("not configured")
        );

        engine
            .handle(
                methods::SAVE_PROVIDER_KEY,
                serde_json::json!({"providerId": "minimax", "key": "secret-2"}),
            )
            .await
            .unwrap();
        assert_eq!(
            engine
                .service
                .providers
                .credentials
                .reveal_key("minimax")
                .await
                .as_deref(),
            Some("secret-2")
        );
        drop(engine);

        // Keys are per-variant and survive restart.
        let restored = LocalEngine::assemble(&config).unwrap();
        assert_eq!(
            restored
                .service
                .providers
                .credentials
                .reveal_key("minimax-cn")
                .await
                .as_deref(),
            Some("secret")
        );
    }

    /// A panic inside the run future must not weld the chat shut (seen in
    /// the wild: the driver task died, `driver_running` never reset, and
    /// every later Stop landed on a task that no longer exists). The queue
    /// settles the Turn as a failure, and the driver stays alive — the next
    /// Continue runs the next message to its own settle.
    #[tokio::test]
    async fn a_panicking_run_settles_the_queue_and_keeps_the_driver_alive() {
        let dir = tempfile::tempdir().unwrap();
        let stream_fn: holt_core::agent::types::StreamFn =
            Arc::new(|_, _, _| panic!("injected provider panic"));
        let config = EngineConfig {
            data_dir: dir.path().into(),
            personal_skills_dir: None,
            stream_fn: Some(stream_fn),
            search_backend_resolver: None,
            clock: None,
            exec_shell: None,
        };
        let engine = LocalEngine::assemble(&config).unwrap();
        engine
            .handle(
                methods::SAVE_PROVIDER_KEY,
                serde_json::json!({"providerId": "minimax", "key": "secret"}),
            )
            .await
            .unwrap();
        let run = |id: String| {
            serde_json::json!({
                "chatId": "chat-1",
                "command": {
                    "kind": "run",
                    "messageId": id,
                    "request": {
                        "prompt": "hello",
                        "provider": "minimax",
                        "model": "minimax/MiniMax-M3.1-Flash",
                        "reasoning": null,
                        "modelOptions": {},
                        "cwd": dir.path(),
                        "sandbox": "workspace-write"
                    }
                }
            })
        };
        engine
            .handle(methods::QUEUE_COMMAND, run("message-1".into()))
            .await
            .unwrap();
        let chat = engine.service.runtime.chat("chat-1");
        let mut watch = chat.queue.lock().unwrap().tx.subscribe();
        // The panicked Turn settles as a failure: paused with no pending work
        // left. The queue frame carries no error — the panic reaches the user
        // as an Error part on the conversation (ADR-storage-errors-surface-outside-the-queue).
        let settled = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if watch.borrow()["paused"] == true {
                    break;
                }
                watch.changed().await.unwrap();
            }
        })
        .await;
        if settled.is_err() {
            panic!(
                "queue never paused; last frame: {:?}",
                watch.borrow().clone()
            );
        }
        let frame = watch.borrow().clone();
        assert!(frame["error"].is_null(), "unexpected queue frame: {frame}");
        assert!(
            frame["storageError"].is_null(),
            "unexpected queue frame: {frame}"
        );
        assert!(frame["pending"].as_array().unwrap().is_empty());
        // The panic detail reaches the user where a Turn failure lives: as an
        // Error part on the conversation (ADR-storage-errors-surface-outside-the-queue).
        let reported = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let reported = chat.transcript.read().unwrap().iter().any(|entry| {
                    entry.id == "message-1-panic-error"
                        && entry.parts.iter().any(|part| {
                            matches!(
                                part,
                                holt_doc::MessagePart::Error { message, .. }
                                    if message.contains("injected provider panic")
                            )
                        })
                });
                if reported {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(
            reported.is_ok(),
            "the panicked Turn reports on the transcript; frame: {frame}; entries: {:?}",
            chat.transcript
                .read()
                .unwrap()
                .iter()
                .map(|entry| entry.id.clone())
                .collect::<Vec<_>>()
        );

        // The driver must still be alive: Continue runs the next message to
        // its own (panicking) settle instead of parking it forever.
        engine
            .handle(methods::QUEUE_COMMAND, run("message-2".into()))
            .await
            .unwrap();
        engine
            .handle(
                methods::CONTINUE_MESSAGE_QUEUE,
                serde_json::json!({"chatId": "chat-1"}),
            )
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let queue = watch.borrow().clone();
                if queue["paused"] == true
                    && queue["activeMessageId"].is_null()
                    && queue["pending"].as_array().unwrap().is_empty()
                {
                    break;
                }
                watch.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
    }

    /// The retired invokeSkill command is refused outright (ADR-skill-invocation-is-an-inline-mention):
    /// skills ride ordinary messages as inline `$` mentions, so nothing
    /// parks at the queue head through this path.
    #[tokio::test]
    async fn invoke_skill_command_is_retired_without_touching_the_queue() {
        let dir = tempfile::tempdir().unwrap();
        let personal = dir.path().join("personal");
        std::fs::create_dir_all(personal.join("grill")).unwrap();
        std::fs::write(
            personal.join("grill").join("SKILL.md"),
            "---\nname: grill\ndescription: Grill plans.\n---\nbody\n",
        )
        .unwrap();
        let config = EngineConfig {
            data_dir: dir.path().into(),
            personal_skills_dir: Some(personal),
            stream_fn: None,
            search_backend_resolver: None,
            clock: None,
            exec_shell: None,
        };
        let engine = LocalEngine::assemble(&config).unwrap();

        let invoke = |message_id: &str, name: &str| {
            serde_json::json!({
                "chatId": "chat-1",
                "command": {
                    "kind": "invokeSkill",
                    "messageId": message_id,
                    "name": name,
                    "extraInstructions": "focus on the data layer",
                    "request": {
                        "prompt": "",
                        "provider": "openai",
                        "model": "openai/gpt-5.4",
                        "reasoning": null,
                        "modelOptions": {},
                        "cwd": dir.path(),
                        "sandbox": "workspace-write"
                    }
                }
            })
        };

        // The dedicated command is retired (ADR-skill-invocation-is-an-inline-mention): skills ride ordinary
        // messages as inline `$` mentions, so ANY invokeSkill payload —
        // known name included — is refused. The queue watch is the
        // observable state: nothing pending, not paused.
        let known = engine
            .handle(methods::QUEUE_COMMAND, invoke("message-2", "grill"))
            .await;
        let Err(error) = known else {
            panic!("the retired invokeSkill command must fail the RPC");
        };
        assert!(error.to_string().contains("inline $ mentions"), "{error}");
        let chat = engine.service.runtime.chat("chat-1");
        let watch = chat
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .tx
            .subscribe();
        let state = watch.borrow();
        assert_eq!(state["pending"].as_array().map(Vec::len), Some(0));
        assert_ne!(state["paused"], true);
        drop(engine);
    }

    #[tokio::test]
    async fn removing_a_key_preserves_persisted_chat_selection() {
        let dir = tempfile::tempdir().unwrap();
        let config = EngineConfig {
            data_dir: dir.path().into(),
            personal_skills_dir: None,
            stream_fn: None,
            search_backend_resolver: None,
            clock: None,
            exec_shell: None,
        };
        let engine = LocalEngine::assemble(&config).unwrap();
        engine
            .handle(
                methods::SAVE_PROVIDER_KEY,
                serde_json::json!({"providerId": "openai", "key": "secret"}),
            )
            .await
            .unwrap();
        engine
            .handle(
                methods::MUTATE,
                serde_json::json!({
                    "op": "createChat",
                    "chatId": "chat-1",
                    "config": {
                        "provider": "openai",
                        "model": "openai/gpt-5.4",
                        "reasoning": "high",
                        "modelOptions": {},
                        "sandbox": "workspace-write"
                    }
                }),
            )
            .await
            .unwrap();
        engine
            .handle(
                methods::REMOVE_PROVIDER_KEY,
                serde_json::json!({"providerId": "openai"}),
            )
            .await
            .unwrap();
        drop(engine);

        let engine = LocalEngine::assemble(&config).unwrap();
        {
            let chats = engine.service.runtime.chats.read().unwrap();
            let selection = chats[0].config.as_ref().unwrap();
            assert_eq!(selection.provider.as_str(), "openai");
            assert_eq!(selection.model, "openai/gpt-5.4");
        }
        assert!(
            engine
                .service
                .providers
                .credentials
                .reveal_key("openai")
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn create_chat_updates_chat_and_transcript_watches() {
        use futures::StreamExt;

        let dir = tempfile::tempdir().unwrap();
        let engine = LocalEngine::assemble(&EngineConfig {
            data_dir: dir.path().to_path_buf(),
            personal_skills_dir: None,
            stream_fn: None,
            search_backend_resolver: None,
            clock: None,
            exec_shell: None,
        })
        .unwrap();
        let RpcReply::Stream(mut chats) = engine
            .handle(methods::WATCH_CHATS, serde_json::json!({}))
            .await
            .unwrap()
        else {
            panic!("WatchChats did not return a stream");
        };
        assert_eq!(chats.next().await.unwrap(), serde_json::json!([]));

        engine
            .handle(
                methods::MUTATE,
                serde_json::json!({
                    "op": "createChat",
                    "chatId": "chat-1",
                    "deviceId": engine.engine_info().device_id,
                }),
            )
            .await
            .unwrap();
        assert_eq!(chats.next().await.unwrap()[0]["id"], "chat-1");

        let RpcReply::Stream(mut transcript) = engine
            .handle(
                methods::WATCH_DOC_MESSAGES,
                serde_json::json!({ "chatId": "chat-1" }),
            )
            .await
            .unwrap()
        else {
            panic!("WatchDocMessages did not return a stream");
        };
        assert_eq!(
            transcript.next().await.unwrap(),
            serde_json::json!({ "reset": [] })
        );
    }

    #[tokio::test]
    async fn set_chat_archived_flips_persists_and_survives_restart() {
        use futures::StreamExt;

        let dir = tempfile::tempdir().unwrap();
        let config = EngineConfig {
            data_dir: dir.path().to_path_buf(),
            personal_skills_dir: None,
            stream_fn: None,
            search_backend_resolver: None,
            clock: None,
            exec_shell: None,
        };
        let engine = LocalEngine::assemble(&config).unwrap();
        let RpcReply::Stream(mut chats) = engine
            .handle(methods::WATCH_CHATS, serde_json::json!({}))
            .await
            .unwrap()
        else {
            panic!("WatchChats did not return a stream");
        };
        assert_eq!(chats.next().await.unwrap(), serde_json::json!([]));

        engine
            .handle(
                methods::MUTATE,
                serde_json::json!({ "op": "createChat", "chatId": "chat-1" }),
            )
            .await
            .unwrap();
        chats.next().await.unwrap();

        engine
            .handle(
                methods::MUTATE,
                serde_json::json!({
                    "op": "setChatArchived",
                    "chatId": "chat-1",
                    "archived": true,
                }),
            )
            .await
            .unwrap();
        let frame = chats.next().await.unwrap();
        assert_eq!(frame[0]["archived"], serde_json::json!(true));

        // Unknown chat is an idempotent no-op, not an error.
        engine
            .handle(
                methods::MUTATE,
                serde_json::json!({
                    "op": "setChatArchived",
                    "chatId": "missing",
                    "archived": true,
                }),
            )
            .await
            .unwrap();
        drop(chats);
        drop(engine);

        // The flag persists: a fresh engine replays it, and unarchive
        // round-trips.
        let engine = LocalEngine::assemble(&config).unwrap();
        let RpcReply::Stream(mut chats) = engine
            .handle(methods::WATCH_CHATS, serde_json::json!({}))
            .await
            .unwrap()
        else {
            panic!("WatchChats did not return a stream");
        };
        let frame = chats.next().await.unwrap();
        assert_eq!(frame[0]["archived"], serde_json::json!(true));

        engine
            .handle(
                methods::MUTATE,
                serde_json::json!({
                    "op": "setChatArchived",
                    "chatId": "chat-1",
                    "archived": false,
                }),
            )
            .await
            .unwrap();
        let frame = chats.next().await.unwrap();
        assert_eq!(frame[0]["archived"], serde_json::json!(false));
    }

    #[tokio::test]
    async fn set_chat_pinned_flips_persists_and_survives_restart() {
        use futures::StreamExt;

        let dir = tempfile::tempdir().unwrap();
        let config = EngineConfig {
            data_dir: dir.path().to_path_buf(),
            personal_skills_dir: None,
            stream_fn: None,
            search_backend_resolver: None,
            clock: None,
            exec_shell: None,
        };
        let engine = LocalEngine::assemble(&config).unwrap();
        let RpcReply::Stream(mut chats) = engine
            .handle(methods::WATCH_CHATS, serde_json::json!({}))
            .await
            .unwrap()
        else {
            panic!("WatchChats did not return a stream");
        };
        assert_eq!(chats.next().await.unwrap(), serde_json::json!([]));

        engine
            .handle(
                methods::MUTATE,
                serde_json::json!({ "op": "createChat", "chatId": "chat-1" }),
            )
            .await
            .unwrap();
        chats.next().await.unwrap();

        engine
            .handle(
                methods::MUTATE,
                serde_json::json!({
                    "op": "setChatPinned",
                    "chatId": "chat-1",
                    "pinned": true,
                }),
            )
            .await
            .unwrap();
        let frame = chats.next().await.unwrap();
        assert_eq!(frame[0]["pinned"], serde_json::json!(true));

        // Unknown chat is an idempotent no-op, not an error.
        engine
            .handle(
                methods::MUTATE,
                serde_json::json!({
                    "op": "setChatPinned",
                    "chatId": "missing",
                    "pinned": true,
                }),
            )
            .await
            .unwrap();
        drop(chats);
        drop(engine);

        // The flag persists: a fresh engine replays it, and unpin round-trips.
        let engine = LocalEngine::assemble(&config).unwrap();
        let RpcReply::Stream(mut chats) = engine
            .handle(methods::WATCH_CHATS, serde_json::json!({}))
            .await
            .unwrap()
        else {
            panic!("WatchChats did not return a stream");
        };
        let frame = chats.next().await.unwrap();
        assert_eq!(frame[0]["pinned"], serde_json::json!(true));

        engine
            .handle(
                methods::MUTATE,
                serde_json::json!({
                    "op": "setChatPinned",
                    "chatId": "chat-1",
                    "pinned": false,
                }),
            )
            .await
            .unwrap();
        let frame = chats.next().await.unwrap();
        assert_eq!(frame[0]["pinned"], serde_json::json!(false));
    }

    #[tokio::test]
    async fn mark_chat_seen_stamps_persists_and_skips_already_seen() {
        use futures::StreamExt;

        let dir = tempfile::tempdir().unwrap();
        let config = EngineConfig {
            data_dir: dir.path().to_path_buf(),
            personal_skills_dir: None,
            stream_fn: None,
            search_backend_resolver: None,
            clock: None,
            exec_shell: None,
        };
        let engine = LocalEngine::assemble(&config).unwrap();
        let RpcReply::Stream(mut chats) = engine
            .handle(methods::WATCH_CHATS, serde_json::json!({}))
            .await
            .unwrap()
        else {
            panic!("WatchChats did not return a stream");
        };
        assert_eq!(chats.next().await.unwrap(), serde_json::json!([]));

        engine
            .handle(
                methods::MUTATE,
                serde_json::json!({ "op": "createChat", "chatId": "chat-1" }),
            )
            .await
            .unwrap();
        chats.next().await.unwrap();

        // The Done-badge precondition: a message newer than the (absent)
        // seen marker.
        engine.service.runtime.chats.write().unwrap()[0].last_message_at = Some(chrono::Utc::now());
        engine.service.runtime.publish_chats();
        let frame = chats.next().await.unwrap();
        assert_eq!(frame[0]["lastSeenAt"], serde_json::Value::Null);

        engine
            .handle(
                methods::MUTATE,
                serde_json::json!({ "op": "markChatSeen", "chatId": "chat-1" }),
            )
            .await
            .unwrap();
        let frame = chats.next().await.unwrap();
        let parse_stamp = |field: &str| -> chrono::DateTime<chrono::Utc> {
            serde_json::from_value(frame[0][field].clone())
                .unwrap_or_else(|error| panic!("{field} not an RFC3339 stamp: {error}"))
        };
        assert!(
            parse_stamp("lastSeenAt") >= parse_stamp("lastMessageAt"),
            "seen marker must clear unseen"
        );

        // Re-marking a seen chat neither moves the marker nor republishes.
        let probe = engine.service.runtime.chats_tx.subscribe();
        engine
            .handle(
                methods::MUTATE,
                serde_json::json!({ "op": "markChatSeen", "chatId": "chat-1" }),
            )
            .await
            .unwrap();
        assert!(!probe.has_changed().unwrap());

        // Unknown chat is an idempotent no-op, not an error.
        engine
            .handle(
                methods::MUTATE,
                serde_json::json!({ "op": "markChatSeen", "chatId": "missing" }),
            )
            .await
            .unwrap();
        drop(chats);
        drop(engine);

        // The marker persists: a fresh engine serves the chat as seen.
        let engine = LocalEngine::assemble(&config).unwrap();
        let chats = engine.service.runtime.chats.read().unwrap();
        assert!(chats[0].last_seen_at.is_some());
    }

    #[tokio::test]
    async fn delete_chat_removes_persists_and_drops_transcript() {
        use futures::StreamExt;

        let dir = tempfile::tempdir().unwrap();
        let config = EngineConfig {
            data_dir: dir.path().to_path_buf(),
            personal_skills_dir: None,
            stream_fn: None,
            search_backend_resolver: None,
            clock: None,
            exec_shell: None,
        };
        let engine = LocalEngine::assemble(&config).unwrap();
        let RpcReply::Stream(mut chats) = engine
            .handle(methods::WATCH_CHATS, serde_json::json!({}))
            .await
            .unwrap()
        else {
            panic!("WatchChats did not return a stream");
        };
        assert_eq!(chats.next().await.unwrap(), serde_json::json!([]));

        for chat_id in ["chat-1", "chat-2"] {
            engine
                .handle(
                    methods::MUTATE,
                    serde_json::json!({ "op": "createChat", "chatId": chat_id }),
                )
                .await
                .unwrap();
            chats.next().await.unwrap();
        }

        // A persisted transcript for chat-1 dies with the chat.
        crate::store::append_transcript_entry(
            dir.path(),
            "chat-1",
            &holt_doc::SessionMessageEntry {
                id: "m1".into(),
                role: holt_doc::MessageRole::User,
                parts: vec![],
                created_at: 42,
                device_id: "device".into(),
                status: None,
                continuation_of: None,
            },
        )
        .unwrap();
        assert!(dir.path().join("transcripts/chat-1.jsonl").exists());

        engine
            .handle(
                methods::MUTATE,
                serde_json::json!({ "op": "deleteChat", "chatId": "chat-1" }),
            )
            .await
            .unwrap();
        let frame = chats.next().await.unwrap();
        let ids: Vec<&str> = frame
            .as_array()
            .unwrap()
            .iter()
            .map(|chat| chat["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["chat-2"]);
        assert!(!dir.path().join("transcripts/chat-1.jsonl").exists());

        // Unknown chat is an idempotent no-op, not an error, with no frame.
        engine
            .handle(
                methods::MUTATE,
                serde_json::json!({ "op": "deleteChat", "chatId": "missing" }),
            )
            .await
            .unwrap();
        drop(chats);
        drop(engine);

        // The deletion persists: a fresh engine only knows chat-2.
        let engine = LocalEngine::assemble(&config).unwrap();
        let chats = engine.service.runtime.chats.read().unwrap();
        let ids: Vec<&str> = chats.iter().map(|chat| chat.id.as_str()).collect();
        assert_eq!(ids, ["chat-2"]);
    }
}
