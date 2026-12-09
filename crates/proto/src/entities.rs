//! Synced entity rows (workspace doc) and local projections.
//!
//! In holt these were synced Postgres rows; in holt they live in the per-org
//! workspace Loro doc with the same field surface.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::agent::WorktreeSpec;
use crate::{AgentRef, ExecutionTarget, PermissionMode, ProviderId, ReasoningLevel};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Device {
    pub id: String,
    pub name: String,
    pub platform: String,
    pub last_seen_at: Option<DateTime<Utc>>,
    /// First registration time (holt devices.created_at — the Devices page
    /// "Added …" fragment). Optional so pre-existing docs stay readable.
    #[serde(default)]
    pub created_at: Option<DateTime<Utc>>,
    /// App version the device's engine last booted with — fleet staleness at a
    /// glance (Devices page). Optional so pre-existing docs stay readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// The Home space (ADR-home-space-for-project-less-chats): the engine-owned default every project-less
/// chat belongs to. Deterministic id — the `wt-`-style convention (ADR-session-worktrees-are-chat-owned-isolation)
/// applied to a singleton — so both ends recognize the row without a schema
/// field. Undeletable and unrenameable; the project picker hides it behind
/// its "Work outside a project" row instead of listing it.
pub const HOME_SPACE_ID: &str = "home";

/// A synced (device, folder) pair — the unit of organization in the sidebar.
/// Sessions belong to exactly one space; the space fixes their host device and
/// base cwd. Folders need not be git repos: `git_detected` is stamped by the
/// owning device (SpacesSync) and gates branch pickers / the diff sidebar on
/// every device without an RPC.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Space {
    pub id: String,
    /// Owning device — fixed at create, immutable.
    pub device_id: String,
    /// Absolute folder path on the owning device.
    pub path: String,
    /// User rename; absent ⇒ display = basename(path).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Owner-stamped: is `path` inside a git work tree?
    #[serde(default)]
    pub git_detected: bool,
    /// Owner-stamped freshness timestamp of the last git check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_checked_at: Option<DateTime<Utc>>,
    /// Owner-stamped when git: canonical checkout identity of the space root
    /// (sha256(deviceId ‖ NUL ‖ git_dir)) — diff grouping key for root sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout_id: Option<String>,
    pub created_at: DateTime<Utc>,
}

impl Space {
    /// Name override, else basename(path), else the path itself.
    /// Lives here (proto) so UI and engine agree on the derivation.
    pub fn display_name(&self) -> &str {
        if let Some(name) = self.name.as_deref()
            && !name.trim().is_empty()
        {
            return name;
        }
        let trimmed = self.path.trim_end_matches(['/', '\\']);
        trimmed
            .rsplit(['/', '\\'])
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.path)
    }
}

/// The chat's execution surface. Every chat is `normal`; `model-setup`
/// marks the retired Settings setup chat (ADR-model-setup-scoped-chat-agent-never-applies), kept only so old rows
/// decode — the engine deletes them on startup (ADR-provider-mode-is-a-chat-mode).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ChatScope {
    #[default]
    Normal,
    ModelSetup,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatConfig {
    /// First-layer Agent choice (REQ-01). Configs stored before external
    /// Agents existed have no `agent` key and decode as the Holt Agent —
    /// an upgrade never turns an existing chat external (REQ-42).
    #[serde(default)]
    pub agent: AgentRef,
    /// Holt Agent only; `None` for an external Agent target. Old configs
    /// carry the provider as a plain string and decode as `Some(..)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderId>,
    pub model: String,
    pub reasoning: Option<ReasoningLevel>,
    #[serde(default)]
    pub model_options: serde_json::Map<String, serde_json::Value>,
    /// The chat's permission mode (ADR-permission-modes-gate-mutations-no-os-sandbox). Configs stored by the sandbox
    /// era carry this under the `sandbox` key — the alias keeps them
    /// readable — and a config without the field defaults to confirm-changes.
    #[serde(default, alias = "sandbox")]
    pub permission_mode: PermissionMode,
    /// The chat's execution surface. Absent on every stored config reads
    /// as `normal`.
    #[serde(default)]
    pub scope: ChatScope,
}

impl ChatConfig {
    /// The agent/provider/model choice this config runs under (REQ-01).
    pub fn execution_target(&self) -> ExecutionTarget {
        ExecutionTarget {
            agent: self.agent.clone(),
            provider: self.provider.clone(),
            model: self.model.clone(),
            reasoning: self.reasoning,
            model_options: self.model_options.clone(),
        }
    }

    /// Replace the agent/provider/model choice, keeping permission mode
    /// and scope. Used by the mid-chat Agent switch (REQ-03).
    pub fn set_execution_target(&mut self, target: ExecutionTarget) {
        self.agent = target.agent;
        self.provider = target.provider;
        self.model = target.model;
        self.reasoning = target.reasoning;
        self.model_options = target.model_options;
    }

    pub fn validate_target(&self) -> Result<(), String> {
        self.execution_target().validate()
    }

    /// The Holt provider id; `None` for an external Agent target.
    pub fn provider_id(&self) -> Option<&ProviderId> {
        self.provider.as_ref()
    }
}

/// The sidebar title ceiling shared by the first-line fallback, manual
/// renames, and automatic titles. Lived in `crates/engine` before the
/// 2026-09-11 title-quality fix; moved here so the engine's framing,
/// enforcement, and this file's naming material quote one number.
pub const TITLE_CHAR_LIMIT: usize = 60;

/// The built-in Title-task style notes (ADR-automatic-titles-run-outside-pi-hooks) — the single source the
/// engine's defaulting and the settings UI's restore-default button share.
/// Style notes only: the engine wraps every title request in a fixed
/// framing (see `title_system_prompt` in `crates/engine`), and the stored
/// instruction rides inside it as user customization that refines, never
/// replaces, the framing.
pub const DEFAULT_TITLE_INSTRUCTION: &str = "Prefer concrete nouns from the user's own words; skip filler like \"chat about\" or \"question about\".";

fn default_title_instruction() -> String {
    DEFAULT_TITLE_INSTRUCTION.to_string()
}

/// Engine-owned title-task configuration (ADR-automatic-titles-run-outside-pi-hooks), persisted per device
/// and read/written only through typed RPC.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TitleSettings {
    /// Provider-qualified model id (`"openai/gpt-5.4"`); `None` disables
    /// automatic titles. Legacy Holt-only spelling: when `target` is set it
    /// wins, and a `model_id` written by an older build reads back as a
    /// Holt [`ExecutionTarget`] (REQ-41/REQ-42).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    /// Explicit auxiliary execution target (REQ-41): an external Agent
    /// instance/model may run automatic titles. Absent on every settings
    /// row written before external Agents — `model_id` keeps its meaning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<ExecutionTarget>,
    /// Style notes sent inside the engine's fixed title framing.
    #[serde(default = "default_title_instruction")]
    pub instruction: String,
}

impl Default for TitleSettings {
    fn default() -> Self {
        Self {
            model_id: None,
            target: None,
            instruction: default_title_instruction(),
        }
    }
}

impl TitleSettings {
    /// The effective title target: the explicit `target` when set, else the
    /// legacy provider-qualified `model_id` as a Holt target, else `None`
    /// (automatic titles disabled — the pre-existing semantics).
    pub fn effective_target(&self) -> Option<ExecutionTarget> {
        if let Some(target) = &self.target {
            return Some(target.clone());
        }
        self.model_id
            .as_deref()
            .and_then(ExecutionTarget::from_qualified_model_id)
    }
}

/// Title settings plus the engine's live validation view of them — the
/// reply shape of both the read and the save RPC.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TitleSettingsState {
    pub settings: TitleSettings,
    /// A visible validation warning (missing provider credentials). A
    /// warning never blocks normal chat Turns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// Engine-owned goal-verifier configuration (ADR-goal-mode-verified-loop-at-turn-settle follow-up): the
/// optional provider-qualified model the goal loop's verification pass
/// rides instead of the chat's own. `None` — the default — keeps the
/// zero-config behavior: every chat's verifier runs on its own model.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoalSettings {
    /// Provider-qualified model id (`"kimi/k2"`); `None` = the chat's model.
    /// Legacy Holt-only spelling, superseded by `target` when both are set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    /// Explicit verifier target (REQ-41): an external Agent instance/model
    /// may verify goals. `None` (with no legacy `model_id`) inherits the
    /// admitted Turn's execution target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<ExecutionTarget>,
}

impl GoalSettings {
    /// The effective verifier override: explicit `target`, else the legacy
    /// provider-qualified `model_id` as a Holt target, else `None`.
    pub fn effective_target(&self) -> Option<ExecutionTarget> {
        if let Some(target) = &self.target {
            return Some(target.clone());
        }
        self.model_id
            .as_deref()
            .and_then(ExecutionTarget::from_qualified_model_id)
    }
}

/// Goal settings plus the engine's live validation view of them — the
/// reply shape of both the read and the save RPC. A warning (missing
/// provider credentials) never blocks goal loops: the verifier silently
/// falls back to the chat's own model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoalSettingsState {
    pub settings: GoalSettings,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// Engine-owned skill-advertisement configuration (ADR-skill-advertisement-opt-out-is-per-skill-device-setting):
/// the skill names the `<available_skills>` system-prompt block must omit.
/// Manual-only skills stay invocable through `$` mentions and the composer's
/// `/` menu; disabled skills are also withheld from model context and the UI
/// refuses their invocation. Names are device-wide and deliberately not
/// validated against any catalog at save time: a skill's roots depend on the
/// chat's cwd, and a stale name for a since-removed skill is harmless.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillSettings {
    /// Sorted, deduplicated skill names marked manual-only.
    #[serde(default)]
    pub manual_only_skills: Vec<String>,
    /// Sorted, deduplicated skill names disabled by the user. The UI keeps
    /// its invocation preferences beside this engine-owned context filter.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_skills: Vec<String>,
}

/// Skill settings plus the engine's live view of them — the reply shape of
/// both the read and the save RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillSettingsState {
    pub settings: SkillSettings,
}

/// One search backend the Settings picker offers (ADR-web-tools-full-text-ungated-pluggable-search), built-in or
/// user-defined:
/// `id` is both the backend kind and its entry id, `name` is its label,
/// and `needs_key` says whether it runs on the user's own API key (a
/// keyless backend is saved without one).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebSearchBackendOption {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub needs_key: bool,
}

/// One configured search backend (ADR-web-tools-full-text-ungated-pluggable-search); `id` equals `kind`. The raw
/// key never rides this view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebSearchEntryView {
    pub id: String,
    pub kind: String,
    /// The vendor's display name.
    pub name: String,
    /// The stored key, masked for display (first/last four characters;
    /// keys of eight or fewer characters show only the ellipsis). `None`
    /// for a keyless backend.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_masked: Option<String>,
}

/// The web-search settings view (ADR-web-tools-full-text-ungated-pluggable-search) — the reply shape of every
/// web-search RPC except reveal: the configured entries, which one the
/// next Turn mounts, the backends the picker offers, and where the user
/// defines their own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebSearchSettingsState {
    /// The active entry's id; `None` leaves web search off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<String>,
    #[serde(default)]
    pub entries: Vec<WebSearchEntryView>,
    /// The Settings picker's options, in picker order: the built-ins,
    /// then the user's own from `custom_file`.
    #[serde(default)]
    pub backends: Vec<WebSearchBackendOption>,
    /// The full path of `search-backends.json`, where the user defines
    /// their own backends; it need not exist.
    #[serde(default)]
    pub custom_file: String,
    /// Why that file could not be used; its backends are left out until
    /// it is fixed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_error: Option<String>,
}

/// Immutable-at-run-start repository context owned by one conversation.
///
/// This is deliberately separate from the live checkout snapshot: another
/// chat may change the branch at the same checkout without changing which
/// branch this conversation belongs to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationSourceContext {
    pub checkout_id: String,
    pub repo_root: String,
    pub cwd: String,
    pub branch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    pub observed_at: DateTime<Utc>,
}

/// Who owns a chat's title (ADR-automatic-titles-run-outside-pi-hooks). `Automatic` titles (the first-line
/// fallback or the one-shot Title task's result) may still be replaced;
/// `UserManual` titles are locked — any rename mutation switches to this
/// state, even when the text is unchanged. Rows that predate this field
/// load as `UserManual` so existing names are never auto-renamed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum TitleSource {
    Automatic,
    #[default]
    UserManual,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Chat {
    pub id: String,
    /// Owning (host) device.
    pub device_id: String,
    pub title: Option<String>,
    /// Ownership of `title`; see `TitleSource`.
    #[serde(default)]
    pub title_source: TitleSource,
    /// Set once the chat's one-shot automatic Title task has started. A
    /// restarted engine never retries a started task, so this persists with
    /// the chat.
    #[serde(default)]
    pub title_task_started: bool,
    pub archived: bool,
    /// Sidebar placement: pinned chats collect in the pinned section above
    /// the sorted Sessions list (glossary "Pinned (a chat)"). Placement
    /// only — it gates nothing.
    #[serde(default)]
    pub pinned: bool,
    pub cwd: Option<String>,
    pub branch: Option<String>,
    /// Canonical id of the repo checkout/worktree this chat operates in.
    pub checkout_id: Option<String>,
    /// Repository identity captured for this conversation immediately before
    /// its provider run. Unlike `branch`, this is never inferred from another
    /// chat sharing the same checkout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_context: Option<ConversationSourceContext>,
    pub config: Option<ChatConfig>,
    pub last_message_preview: Option<String>,
    pub last_message_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    /// The space this chat belongs to. Invariant: `Some` for every chat —
    /// project-less chats belong to the Home space (ADR-home-space-for-project-less-chats), and boot
    /// adopts any legacy `None` rows into it. Rows whose space id no longer
    /// resolves are not rendered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_id: Option<String>,
    /// Synced LWW seen marker — compared against `last_message_at` to derive
    /// the "completed (finished but unseen)" indicator. Reading a chat on any
    /// device clears the badge everywhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_at: Option<DateTime<Utc>>,
    /// Which sync room generation serves this chat:
    /// `None`/1 = legacy s2 loro room, 2 = chat2 dumb relay. The HOST flips
    /// this in the same breath as seeding the chat2 checkpoint; every device
    /// dials the room the registry names. Per-chat and instantly revertible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_gen: Option<u32>,
    /// The overflow fallback (ADR-compaction-is-not-a-turn): the last Turn ended on a context
    /// overflow, so the next Turn compacts unconditionally before its
    /// first request. Consumed by that Turn.
    #[serde(default)]
    pub compact_before_next_turn: bool,
    /// Plan Mode (ADR-plan-mode-is-an-independent-approval-checkpoint): the chat's planning checkpoint, orthogonal to
    /// the permission mode. `None` — the chat is not planning. Restored by
    /// restart; recovery never starts a Turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_mode: Option<ChatPlanState>,
    /// Session-worktree isolation intent (ADR-session-worktrees-are-chat-owned-isolation): `Some` pins every run
    /// of this chat to a dedicated linked worktree of `repo_path`, materialized
    /// at admission from `base` on first use. Absorbed at command acceptance
    /// and never cleared — the request's cwd is only a fallback for chats
    /// without one, so a mid-queue message can never fall back to the main
    /// checkout. Shares the run-carried `WorktreeSpec` shape on purpose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeSpec>,
    /// Provider Mode (ADR-provider-mode-is-a-chat-mode): the chat's Turns may propose provider and
    /// model catalog changes and request keys. Mutually exclusive with Plan
    /// Mode; exiting keeps pending cards writable.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub provider_mode: bool,
    /// Set on Chats a Routine run created (ADR-routines-fire-in-process-and-coalesce-missed-fires); `None` for every
    /// other chat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routine_run: Option<crate::RoutineRunMarker>,
    /// Goal mode (ADR-goal-mode-verified-loop-at-turn-settle): the chat's durable objective and its loop
    /// state. `None` — no goal was ever set, or the verifier judged the
    /// last one complete. Restored by restart; reconciliation at boot
    /// pauses an `Active` goal whose queue holds no continuation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<ChatGoalState>,
}

/// A chat's Plan Mode state (ADR-plan-mode-is-an-independent-approval-checkpoint): the permission mode captured on
/// entry — restored on plan approval, never on explicit exit. The plan
/// itself lives in the conversation (a `<proposed_plan>` block in the
/// assistant's text); there is no per-revision state to track.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatPlanState {
    pub entry_permission_mode: PermissionMode,
}

/// Where a chat's goal loop stands (ADR-goal-mode-verified-loop-at-turn-settle).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GoalStatus {
    /// Turn settles run the verifier; `CONTINUE` verdicts enqueue the next
    /// step.
    Active,
    /// The loop is stopped but the objective is kept: interrupted or failed
    /// Turn, a paused queue swallowing the continuation, the caps, or the
    /// user. `SetGoalPaused(false)` resumes it.
    Paused,
    /// The verifier judged the goal unmeetable. Kept so the user sees the
    /// verdict; resuming re-enters `Active`.
    Blocked,
}

/// A chat's Goal Mode state (ADR-goal-mode-verified-loop-at-turn-settle): the durable objective plus the
/// loop's counters. There is no verdict history — terminal transitions land
/// as Transcript Notice rows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatGoalState {
    pub text: String,
    /// Identity shared with the queue checkpoint and verifier. Legacy goals
    /// without an identity open paused and acquire one on the next action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    /// The verifier-given short name the card shows instead of the raw
    /// objective. `None` until the first verifier pass names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The verifier-maintained plan, refreshed on every pass: a step flips
    /// to `done` only on concrete evidence.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<GoalStep>,
    pub status: GoalStatus,
    /// Continuations enqueued so far (the chip's "round n").
    pub iteration: u32,
    /// Consecutive Succeeded Turns with no tool call and no change set.
    pub no_progress: u32,
    /// Consecutive evaluation failures (provider error or garbled verdict);
    /// a parsed verdict resets it.
    pub eval_failures: u32,
    pub started_at: DateTime<Utc>,
    /// The last verdict's one-line reason, surfaced on the chip's menu.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reason: Option<String>,
    /// When a continuation last spelled the objective out verbatim in the
    /// History (epoch millis). `None` until the first objective prompt is queued. A
    /// compaction summary newer than this may have folded the objective
    /// away, so the next continuation restates it in full; otherwise
    /// continuations point back at it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub objective_stated_at: Option<i64>,
}

/// Marker appended to the first goal prompt and rendered as a transcript directive.
pub const GOAL_BLOCK_HEADER: &str =
    "Goal armed: this objective drives a verified loop; each settled Turn is judged against it.";

/// Live engine work for a goal. The queue watch carries this independently
/// of the durable goal row so the UI can follow an in-flight clear.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoalActivity {
    pub generation: Option<String>,
    pub phase: GoalActivityPhase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GoalActivityPhase {
    Starting,
    Queued,
    Working,
    Checking,
    Stopping,
    AwaitingAnswer,
    Paused,
    Blocked,
}

/// One step of the goal's verifier-maintained plan (ADR-goal-mode-verified-loop-at-turn-settle).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoalStep {
    pub text: String,
    #[serde(default)]
    pub done: bool,
}

/// Which goal-loop transition a lifecycle notice records (ADR-goal-mode-verified-loop-at-turn-settle).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GoalEvent {
    Achieved,
    Blocked,
    Paused,
    Cleared,
}

/// What queued one goal-loop continuation (ADR-goal-mode-verified-loop-at-turn-settle).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind", content = "n")]
pub enum GoalRoundKind {
    /// A `CONTINUE` verdict queued round `n` (the card's "round n").
    Continue(u32),
    /// The user resumed a paused or blocked goal.
    Resume,
    /// The verifier failed before reaching a verdict; the loop keeps going.
    Retry,
}

/// The `GetPlanMode` reply: the chat's Plan Mode view.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanModeState {
    pub active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_permission_mode: Option<PermissionMode>,
}

/// The `GetProviderMode` reply: the chat's Provider Mode view.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderModeState {
    pub active: bool,
}

impl Chat {
    /// True when this chat syncs over the chat2 dumb relay.
    pub fn on_chat2(&self) -> bool {
        self.room_gen.unwrap_or(1) >= 2
    }
}

impl Chat {
    /// True when the chat has activity the user hasn't seen on any device.
    pub fn unseen(&self) -> bool {
        match (self.last_message_at, self.last_seen_at) {
            (Some(msg), Some(seen)) => msg > seen,
            (Some(_), None) => true,
            (None, _) => false,
        }
    }
}

/// Display status for a chat row/tab: the four user-facing states plus a
/// distinct Errored. Derived — never stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ChatIndicator {
    Working,
    AwaitingInput,
    Errored,
    /// Finished running (or errored out) but not seen yet on any device.
    Completed,
    Idle,
}

/// Derive the display status. `live` must already be staleness-gated by the
/// caller (the UI's 45s window) — pass `None` for a stale/absent session row.
pub fn chat_indicator(chat: &Chat, live: Option<&Session>) -> ChatIndicator {
    match live.map(|s| s.status) {
        Some(SessionStatus::Working) | Some(SessionStatus::Compacting) => ChatIndicator::Working,
        Some(SessionStatus::AwaitingInput) => ChatIndicator::AwaitingInput,
        Some(SessionStatus::Errored) if chat.unseen() => ChatIndicator::Errored,
        _ if chat.unseen() => ChatIndicator::Completed,
        _ => ChatIndicator::Idle,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SessionStatus {
    Idle,
    Working,
    AwaitingInput,
    Errored,
    /// A manual `/compact` is running (ADR-compaction-is-not-a-turn): the summary request is
    /// in flight. Displayed like `Working` with the same interrupt
    /// affordance; never set by the automatic in-Turn compaction.
    Compacting,
}

/// Live run status for a chat — drives the Working indicator and sidebar status dots.
/// Staleness-checked client-side against `updated_at` so a crashed backend never shows
/// an eternal "Working".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    pub chat_id: String,
    pub device_id: String,
    pub status: SessionStatus,
    pub started_at: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Repo {
    pub path: String,
    pub name: String,
    pub default_branch: Option<String>,
}

/// One row of `ListRefs`: a branch plus its checkout state — whether it is
/// the repo's current (main-checkout) branch and whether it is materialized
/// as a linked worktree. Drives the composer's ref picker (`current` /
/// `worktree` tags) and the checkout-kind selector.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoRef {
    pub name: String,
    /// Checked out in the repo's MAIN folder right now.
    #[serde(default)]
    pub current: bool,
    /// Path of the linked worktree this branch is checked out in, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
}

/// The first line of a `SwitchRef`/`CreateBranch` refusal error whose dirty
/// tree would be overwritten (ADR-branch-is-live-working-tree-state): the engine formats it followed by
/// one blocking file path per line, and the UI parses it back to raise the
/// inform-only switch dialog. The error channel is stringly by design; this
/// shared constant is its one definition, with tests pinning the shape on
/// both sides.
pub const SWITCH_REFUSAL_MARKER: &str =
    "switch refused: uncommitted changes would be overwritten by checkout:";

/// Public Git reference attached to a commit in the history graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GitHistoryRefKind {
    Branch,
    Remote,
    Tag,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitHistoryRef {
    pub kind: GitHistoryRefKind,
    pub label: String,
}

/// One topologically ordered row in the repository history graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitHistoryCommit {
    pub sha: String,
    pub parent_shas: Vec<String>,
    pub subject: String,
    pub author_name: String,
    pub author_email: String,
    pub authored_at: String,
    #[serde(default)]
    pub refs: Vec<GitHistoryRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitHistoryPage {
    pub commits: Vec<GitHistoryCommit>,
    pub head_sha: Option<String>,
    pub next_cursor: Option<usize>,
    pub total_count: Option<usize>,
    /// Number of commits reachable from the active checkout's HEAD.
    #[serde(default)]
    pub head_commit_count: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Worktree {
    pub repo_path: String,
    pub path: String,
    pub branch: String,
    /// Generated worktree folder name (`holt/<name>` is its branch).
    #[serde(default)]
    pub name: String,
    /// Canonical checkout identity (device-scoped hash of the git dir).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderEntry {
    pub name: String,
    pub is_dir: bool,
    pub is_repo: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderListing {
    pub path: String,
    pub entries: Vec<FolderEntry>,
    /// True when the listing hit the entry cap.
    #[serde(default)]
    pub truncated: bool,
}

/// A browse root beyond home: a mounted drive/volume (or the system root).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DriveEntry {
    /// Display name (volume label / mount folder name; "System" for `/`).
    pub name: String,
    /// Absolute mount point.
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DriveListing {
    pub drives: Vec<DriveEntry>,
}

/// A workspace-relative file or directory returned by `SearchFiles`.
/// Contents deliberately never cross this boundary: mentioning a path leaves
/// the provider to read it through its normal workspace tools when needed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileSearchMatch {
    pub path: String,
    pub is_dir: bool,
}

/// What one File-sidebar entry is, after the engine resolved its symlinks.
/// Directory/File describe plain entries; the symlink variants carry whether
/// the entry may be expanded/read inside the sidebar (`SymlinkInside`) or must
/// stay a dead-end row with an external-open affordance (`SymlinkOutside`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WorkspaceEntryKind {
    Directory,
    File,
    /// A symlink whose resolved target stays inside the tree root.
    /// `targetIsDir` drives the disclosure affordance; `resolvedPath` is the
    /// canonical target the engine reads through (alias-aware tab identity).
    SymlinkInside {
        target_is_dir: bool,
        resolved_path: String,
    },
    /// A symlink whose resolved target left the tree root — shown, never
    /// traversed, opened, or edited by the sidebar.
    SymlinkOutside {
        target_is_dir: bool,
    },
    /// A symlink whose target does not exist.
    SymlinkBroken,
}

/// One row of a `ListWorkspaceEntries` reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceEntry {
    pub name: String,
    /// Absolute path of the entry itself (symlinks not resolved).
    pub path: String,
    pub kind: WorkspaceEntryKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

/// One directory level of a Space's working directory (File sidebar).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceListing {
    /// The canonical directory that was listed.
    pub path: String,
    pub entries: Vec<WorkspaceEntry>,
    /// True when the listing hit the entry cap.
    #[serde(default)]
    pub truncated: bool,
}

/// The working-tree Git status of one path, as the File sidebar's
/// decorations render it (ticket 10). Computed fresh against the live
/// working tree — never inherited from a checkout-diff scope
/// (working-tree/branch/turn/commit), which keys on a chosen base.
///
/// Rename detection is deliberately off: libgit2 keys detected renames at
/// the OLD path, which a live tree cannot show. A moved file surfaces
/// under its new name as `Untracked` (unstaged) or `Added` (staged), and
/// the vacated old name reports `Deleted` — invisible to the tree, where
/// the file is simply gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WorkspaceGitStatusKind {
    /// Matches git's ignore rules (or lives inside an ignored directory).
    /// Drives subdued styling, not a marker letter.
    Ignored,
    /// On disk, untracked by git, and not ignored.
    Untracked,
    /// Newly created and staged (`git add` of a new file).
    Added,
    /// Content changes against HEAD or the index — staged or unstaged.
    Modified,
    /// Tracked but missing from the working tree.
    Deleted,
    /// Unmerged path in an in-progress merge. First-class so the sidebar
    /// and the Git panel both see conflict state without deriving it; the
    /// file sidebar styles it like `Modified`.
    Conflicted,
}

/// One row of a [`WorkspaceGitStatus`] snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceGitStatusEntry {
    /// Repo-relative path, libgit2's trailing `/` on whole untracked or
    /// ignored directories stripped. A directory entry classifies its
    /// descendants too: a row under it inherits the directory's kind when
    /// nothing more specific matches.
    pub path: String,
    /// The collapsed kind the File sidebar's decorations render: one kind
    /// per entry, per the precedence in the engine's classifier (conflicted
    /// beats modified, staged beats unstaged).
    pub kind: WorkspaceGitStatusKind,
    /// The porcelain index side (`git status --porcelain`'s X column): what
    /// staging captured, when it differs from HEAD. `None` when the index
    /// side is clean (or the entry is ignored/untracked-only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<WorkspaceGitStatusKind>,
    /// The porcelain worktree side (the Y column): unstaged working-tree
    /// state, `Untracked` included. `None` when the worktree side is clean.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorkspaceGitStatusKind>,
    /// True when the entry is a whole directory (libgit2 spells collapsed
    /// untracked/ignored directory entries with a trailing `/`). The path
    /// keeps its stripped spelling; this flag carries the fact forward.
    #[serde(default)]
    pub is_dir: bool,
}

/// One `WatchWorkspaceGitStatus` frame: the working-tree status list for a
/// watched root. Untracked and ignored directories are reported whole
/// (never recursed), so a large ignored directory costs one entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceGitStatus {
    /// The canonical absolute workdir the entry paths are relative to.
    /// `None` when the watched root is not inside a git work tree (a
    /// non-Git Space): decorations off, not an error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
    pub entries: Vec<WorkspaceGitStatusEntry>,
    /// A git failure, distinguishable from a clean tree: the frame carries
    /// no entries and the tree stays usable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The line-ending shape a text file was read with. Saving must reproduce
/// what the file had; `Mixed` is reported so the editor can treat the file
/// conservatively instead of silently normalizing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WorkspaceLineEndings {
    Lf,
    Crlf,
    Mixed,
    /// No line terminator at all (empty or single-line files).
    None,
}

/// One coalesced `WatchWorkspaceEntries` frame: the absolute paths that
/// changed under the watched root since the last frame (creations,
/// modifications, renames, deletions — the UI decides what to re-read).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceWatchFrame {
    pub paths: Vec<String>,
}

/// The `SaveWorkspaceFile` reply. A version conflict is a REPLY, not an RPC
/// error: the UI keeps the draft and offers the resolution workflow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceFileSave {
    pub status: WorkspaceSaveStatus,
    /// The new disk version token after a successful save.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// The disk version that replaced the expected one on a conflict — the
    /// baseline for a fresh decision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_version: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WorkspaceSaveStatus {
    Saved,
    /// The disk version moved since the read the save was based on. Nothing
    /// was written; the draft is untouched.
    VersionConflict,
}

/// The `ReadWorkspaceFile` reply: either editable UTF-8 `text` plus the
/// source facts a later save must preserve, or a typed reason the file
/// cannot be opened in the editor (with an external-open affordance).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceFileRead {
    /// The canonical path the engine read (a symlink's target when the read
    /// went through an inside-root alias).
    pub path: String,
    /// Disk version token at read time (size + mtime). Opaque to the UI;
    /// later save requests echo it back for conflict detection.
    pub version: String,
    /// Byte length on disk.
    pub bytes: u64,
    /// The file's own bytes started with a UTF-8 BOM.
    #[serde(default)]
    pub bom: bool,
    pub line_endings: WorkspaceLineEndings,
    /// `None` with `unsupportedReason` set when the file cannot be edited:
    /// over the size limit, not valid UTF-8, or binary content. Never a
    /// lossy decode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsupported_reason: Option<String>,
}

/// Which standard skill root an entry was discovered in (ADR-skills-referenced-in-place-from-standard-roots): the
/// project root at the chat's cwd wins over the personal home root, which
/// wins over holt's own data-dir root.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SkillRoot {
    /// `.agents/skills` at the chat's working directory.
    Project,
    /// `~/.agents/skills`.
    Personal,
    /// `~/.holt/skills` (the engine data dir).
    Holt,
}

/// An invocable catalog entry: valid, unshadowed, name-addressable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillEntry {
    pub name: String,
    pub description: String,
    /// Absolute path of the `SKILL.md` — where the read tool finds it and
    /// what invocation chips point at.
    pub file: String,
    pub root: SkillRoot,
    /// The skill opted out of model-visible listings; it stays invocable
    /// through `/skill` only (ADR-metadata-only-skill-advertising).
    #[serde(default)]
    pub disable_model_invocation: bool,
    /// The instructions body (frontmatter stripped) — the Settings detail
    /// pane's read-only preview. Defaulted so older engines still decode.
    #[serde(default)]
    pub content: String,
}

/// A valid skill that lost a name collision to a nearer root: reported so
/// precedence surprises are explainable, never offered for invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShadowedSkillEntry {
    pub name: String,
    pub file: String,
    pub root: SkillRoot,
    /// The root whose same-named skill won.
    pub shadowed_by: SkillRoot,
}

/// A load problem the loader reported: an invalid skill (name ≠ directory,
/// missing/oversized description, …) or a root traversal fault, with the
/// loader's own diagnostic message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InvalidSkillEntry {
    /// The path the diagnostic names — the `SKILL.md`, or the directory for
    /// traversal faults.
    pub file: String,
    pub root: SkillRoot,
    /// Skill name when the entry parsed far enough to have one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub message: String,
}

/// The `ListSkills` reply: everything the `/` menu, the Settings page, and
/// the run loop consume, from one fresh catalog scan (ADR-skills-referenced-in-place-from-standard-roots — no cache).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillListing {
    pub skills: Vec<SkillEntry>,
    pub shadowed: Vec<ShadowedSkillEntry>,
    pub invalid: Vec<InvalidSkillEntry>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffFileSummary {
    pub path: String,
    /// Previous path for renames/copies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    pub status: String,
    pub additions: u32,
    pub deletions: u32,
    #[serde(default)]
    pub binary: bool,
}

/// Working-tree diff for a checkout — latest-only sidecar, 3MiB patch cap.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutDiff {
    pub checkout_id: String,
    pub device_id: String,
    pub cwd: String,
    pub patch: String,
    pub files: Vec<DiffFileSummary>,
    pub additions: u32,
    pub deletions: u32,
    /// True when the patch was truncated at the byte cap ("Partial snapshot").
    pub truncated: bool,
    /// The checkout's current branch shorthand. `None` when HEAD carries no
    /// branch (detached). Derived per capture; read-only labels only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// HEAD's peeled commit sha — the full 40-hex, always the CHECKOUT's
    /// current HEAD (in commit mode the checksum keys the pinned commit, but
    /// this label still describes HEAD). `None` for an unborn HEAD
    /// (a repo with no commits, whose stand-in sha is the null oid). With
    /// `branch: None` and this set, HEAD is detached. Absent fields decode as
    /// `None`: engine and UI assemble in one binary over the in-memory
    /// transport, so no peer sends the old shape (see
    /// ADR-checkout-diff-carries-head-identity).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    /// Content key of this capture: the SHA-256 hex of
    /// `head_sha ‖ NUL ‖ mode ‖ baseRef ‖ patch_bytes`, where `head_sha` is
    /// the capture's own keying sha (the pinned commit in commit mode, HEAD
    /// otherwise), `mode` is the capture's scope wire value ("workingTree",
    /// "branch", "turn", or "commit"), `baseRef` is the scope's base ref or
    /// the empty string, and `patch_bytes` is the (possibly truncated) patch
    /// text. HEAD and the scope fold in, so a commit that leaves the patch
    /// text identical still re-keys the capture.
    pub checksum: String,
    pub updated_at: DateTime<Utc>,
}

/// Provider-neutral lifecycle state for a code change request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ChangeRequestState {
    Open,
    Closed,
    Merged,
}

/// Compact provider-neutral change request metadata for checkout surfaces.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeRequestSummary {
    pub provider: String,
    pub number: u64,
    pub title: String,
    pub url: String,
    pub state: ChangeRequestState,
    pub base_ref: String,
    pub head_ref: String,
}

/// Latest successful change request resolution for one checkout and branch.
///
/// `change_request: None` is an authoritative successful lookup with no match;
/// resolution failures must retain the previous successful snapshot instead.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutChangeRequestStatus {
    pub checkout_id: String,
    pub device_id: String,
    pub cwd: String,
    pub branch: String,
    pub change_request: Option<ChangeRequestSummary>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetCheckoutFileDiffTextRequest {
    pub checkout_id: String,
    pub cwd: String,
    pub path: String,
    #[serde(default)]
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_id: Option<String>,
    /// Pinned commit for History's per-commit diff scope. When present, the
    /// source pair is read from the commit parent and this commit, never from
    /// the live working tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_sha: Option<String>,
    /// The Turn whose immutable change set answers a `turn`-mode read
    /// (ADR-turn-change-sets-and-review): a settled Turn serves its persisted before/after pair;
    /// the live current Turn reads the working tree against its baseline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    pub diff_checksum: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutFileDiffText {
    pub diff_checksum: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_content_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_content_hash: Option<String>,
    pub binary: bool,
    pub truncated: bool,
    #[serde(default)]
    pub stale: bool,
}

/// How one path changed inside a Turn change set (ADR-turn-change-sets-and-review). `Renamed`
/// carries the previous path; a move Git could not pair arrives as separate
/// `Added` and `Deleted` entries instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TurnFileChangeStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
}

/// One changed path in a Turn change set: Git-derived status and line
/// counts. A binary entry keeps its status but carries no content diff, so
/// its line counts stay zero rather than being invented.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnFileChange {
    /// Current path — the destination for a rename.
    pub path: String,
    /// Previous path when Git paired a rename; `None` otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    pub status: TurnFileChangeStatus,
    pub additions: u32,
    pub deletions: u32,
    #[serde(default)]
    pub binary: bool,
}

/// Whether a Turn change set is still moving (the Turn runs) or frozen (the
/// Turn settled, succeeded, failed, or interrupted).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TurnChangeSetPhase {
    Live,
    Final,
}

/// The net file changes between one main-chat Turn's baseline and its live
/// or final working tree (ADR-turn-change-sets-and-review). Empty files mean a zero net change —
/// never a non-Git workspace, which is [`TurnChangeSetReply::Unsupported`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnChangeSet {
    pub chat_id: String,
    /// The Turn's identity: the queued user message it started from.
    pub message_id: String,
    pub phase: TurnChangeSetPhase,
    pub files: Vec<TurnFileChange>,
    pub additions: u32,
    pub deletions: u32,
    #[serde(default)]
    pub truncated: bool,
    pub updated_at: DateTime<Utc>,
}

/// `GetTurnChangeSet` / `WatchTurnChangeSet` reply. `Unsupported` is
/// explicit: a non-Git working directory has no change set, and an empty
/// card must never stand in for it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub enum TurnChangeSetReply {
    Unsupported { reason: String },
    Captured(TurnChangeSet),
}

/// Why one file of a Turn restore was left untouched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TurnRestoreRefusal {
    /// The file changed after the Turn settled; the restore would clobber it.
    Conflict,
    /// A later settled Turn also changed the file, and the file moved on.
    LaterTurn,
    /// The stored side is incomplete (over the per-side cap).
    Truncated,
    /// Binary files keep hashes only; there is no text to write back.
    Binary,
    /// The stored text is not a byte-exact copy (non-UTF-8 source).
    LossyText,
    /// The path leaves the working tree or points into `.git`.
    UnsafePath,
    /// The write itself failed.
    Io { message: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub enum TurnRestoreOutcome {
    Restored,
    AlreadyRestored,
    Refused { reason: TurnRestoreRefusal },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnRestoreFile {
    pub path: String,
    #[serde(flatten)]
    pub outcome: TurnRestoreOutcome,
}

/// Paths of the requested restore that a later settled Turn also changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnRestoreOverlap {
    pub message_id: String,
    pub paths: Vec<String>,
}

/// `RestoreTurnChanges` reply. With `dryRun` the outcomes are what a real
/// call would report and nothing was written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnRestoreReply {
    pub files: Vec<TurnRestoreFile>,
    pub overlaps: Vec<TurnRestoreOverlap>,
}

/// What a rewind does to one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RewindAction {
    /// Written back to its content at the rewind point.
    Restore,
    /// Created after the rewind point: removed.
    Delete,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RewindFile {
    pub path: String,
    pub action: RewindAction,
}

/// Why a file blocks a rewind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RewindConflictReason {
    /// The file no longer holds what the last rewound step left.
    Changed,
    /// The checkpoint kept only the path (over the size cap, or not a
    /// regular file).
    NotStored,
    /// The path would leave the work tree.
    Unsafe,
    /// The work tree holds a change no recorded step or external Turn
    /// checkpoint explains (an unrecorded write landed after the cut
    /// point) — rewind cannot prove what the file should go back to.
    Unrecorded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RewindConflict {
    pub path: String,
    pub reason: RewindConflictReason,
}

/// `RewindToMessage` / `ConfirmRewind` reply. `applied` is false for a
/// plan, and for any rewind a conflict refused — then nothing was
/// written. `turns` and `steps` size the cut for the confirm dialog: the
/// Turns the cut removes, and the recorded steps it undoes. The four
/// summary fields say what a confirm will do around the cut: stop the
/// running Turn, delete the queued items, stop the workflows a cut Turn
/// launched, and how many plain background processes stay running (they
/// carry no Turn attribution — the dialog says so, it does not stop
/// them).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RewindReply {
    /// Opaque identity of the staged plan this reply confirms.
    #[serde(default)]
    pub plan_id: String,
    #[serde(default)]
    pub turns: usize,
    #[serde(default)]
    pub steps: usize,
    #[serde(default)]
    pub will_stop_turn: bool,
    #[serde(default)]
    pub pending_count: u32,
    #[serde(default)]
    pub workflows_to_stop: Vec<String>,
    #[serde(default)]
    pub running_processes: u32,
    pub files: Vec<RewindFile>,
    pub conflicts: Vec<RewindConflict>,
    pub applied: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserProfile {
    pub id: String,
    pub email: String,
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub enum AuthState {
    SignedOut,
    NeedsOrganization {
        user: UserProfile,
    },
    #[serde(rename_all = "camelCase")]
    SignedIn {
        user: UserProfile,
        org_id: Option<String>,
    },
}

/// An open PTY session on the owning device (`OpenTerminal` reply).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalSession {
    pub id: String,
    pub cwd: String,
    /// Shell basename (`zsh`, `bash`, …) for the tab label.
    pub shell: String,
}

/// One `SubscribeTerminal` stream item. `seq` is a per-terminal monotonic counter
/// used for replay resumption (`afterSeq`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum TerminalEvent {
    /// Replay was evicted. The following bytes are only a retained tail;
    /// the UI must disclose that the terminal screen is incomplete.
    Gap { seq: u64 },
    /// Output chunk; `data` is base64 (PTY output is raw bytes, not valid UTF-8).
    Data { seq: u64, data: String },
    #[serde(rename_all = "camelCase")]
    Exit {
        seq: u64,
        exit_code: i32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signal: Option<String>,
    },
}

/// The app's self-update posture (the `UpdateStatus` stream). `available`
/// is set only when a newer release with an asset for this arch exists
/// (plus its manifest digest, where the platform requires one); an
/// install that is not managed still reports availability — but
/// `ApplyUpdate` refuses it, as `managed` says.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStatus {
    pub current_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available: Option<String>,
    /// Whether this install is one the engine can replace in place (an
    /// `.app` bundle, a release-marked Windows directory, an AppImage).
    /// Frames from an older engine decode as `false`.
    #[serde(default)]
    pub managed: bool,
    /// Where an `ApplyUpdate` stands; `Ready` holds until the process
    /// restarts onto the new build.
    #[serde(default)]
    pub phase: UpdatePhase,
    /// Bytes of the release archive downloaded so far (`Downloading`
    /// only).
    #[serde(default)]
    pub downloaded: u64,
    /// The archive's size when the server reported one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    /// Why the last apply failed; cleared by the next one. A cancelled
    /// download is not a failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// `Idle → Downloading → Installing → Ready`. Only `Downloading` can be
/// cancelled (`CancelUpdate`); a failure or cancel returns to `Idle`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UpdatePhase {
    #[default]
    Idle,
    Downloading,
    Installing,
    Ready,
}

/// Live edge-connectivity posture (the `WatchConnectivity` stream): the truth
/// the connection pill, composer honesty, and queued-send badges render.
/// Derived engine-side from the registry room's reconnect state, the OS
/// network-path monitor, and each open chat room's stats.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Connectivity {
    pub state: ConnectivityState,
    /// Epoch ms of the next scheduled registry dial while reconnecting
    /// (0 = none pending / dialing right now). The countdown renders
    /// client-side from this.
    #[serde(default)]
    pub retry_at_ms: i64,
    /// The failure that started the current outage — sticky through the next
    /// attempt (no flicker back to a bare "connecting…"), cleared on rejoin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_failure: Option<String>,
    /// Per-OPEN-chat room state; a chat absent here is unknown (consumers
    /// fall back to the global state).
    #[serde(default)]
    pub chats: Vec<ChatConnectivity>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ConnectivityState {
    /// No edge transports on this profile (local scope) — hide the pill.
    #[default]
    Disabled,
    /// The OS reports no network path.
    Offline,
    /// Edge expected but the registry room is down (dialing/backing off).
    Reconnecting,
    Connected,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatConnectivity {
    pub chat_id: String,
    pub connected: bool,
    /// Local update batches not yet acked by the chat's edge room.
    #[serde(default)]
    pub pending_pushes: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use serde_json::json;

    #[test]
    fn chat_config_defaults_to_holt_and_external_round_trips() {
        // Stored before external Agents: no `agent` key, plain provider.
        let legacy = json!({
            "provider": "openai",
            "model": "openai/gpt-5.4",
            "reasoning": null,
        });
        let config: ChatConfig = serde_json::from_value(legacy).unwrap();
        assert!(config.agent.is_holt());
        assert_eq!(config.provider_id().unwrap().as_str(), "openai");
        assert!(config.validate_target().is_ok());

        // External target: no provider key at all on the wire.
        let mut external = config.clone();
        external.set_execution_target(ExecutionTarget::antigravity(
            "work".into(),
            "gemini-x".into(),
            Some(ReasoningLevel::High),
        ));
        let value = serde_json::to_value(&external).unwrap();
        assert!(value.get("provider").is_none(), "{value}");
        assert_eq!(value["agent"]["kind"], "antigravity");
        assert_eq!(value["agent"]["instanceId"], "work");
        let round: ChatConfig = serde_json::from_value(value).unwrap();
        assert_eq!(round, external);
        assert!(round.validate_target().is_ok());
        assert!(round.provider_id().is_none());

        // Permission mode / scope survive a target swap (switch keeps them).
        let mut with_mode = config;
        with_mode.permission_mode = PermissionMode::FullAccess;
        with_mode.set_execution_target(ExecutionTarget::antigravity("w".into(), "m".into(), None));
        assert_eq!(with_mode.permission_mode, PermissionMode::FullAccess);
    }

    #[test]
    fn title_and_goal_settings_read_legacy_model_id_as_holt_target() {
        let title: TitleSettings = serde_json::from_str(r#"{"modelId":"openai/gpt-5.4"}"#).unwrap();
        assert_eq!(title.instruction, DEFAULT_TITLE_INSTRUCTION);
        let target = title
            .effective_target()
            .expect("legacy id maps to Holt target");
        assert!(target.agent.is_holt());
        assert_eq!(target.provider_id().unwrap().as_str(), "openai");
        assert_eq!(target.model, "openai/gpt-5.4");

        let goal: GoalSettings = serde_json::from_str(r#"{"modelId":"kimi/k2"}"#).unwrap();
        assert_eq!(goal.effective_target().unwrap().model, "kimi/k2");
        assert!(GoalSettings::default().effective_target().is_none());

        // An explicit external target wins over a stale legacy id.
        let both: GoalSettings = serde_json::from_value(json!({
            "modelId": "kimi/k2",
            "target": {
                "agent": {"kind": "antigravity", "instanceId": "work"},
                "model": "gemini-x",
                "reasoning": null,
            },
        }))
        .unwrap();
        let target = both.effective_target().unwrap();
        assert_eq!(target.agent.instance_id(), Some("work"));
        assert!(target.validate().is_ok());
    }

    // Session worktrees (ADR-session-worktrees-are-chat-owned-isolation): rows stored before the field existed
    // decode with `worktree: None`; new rows round-trip the intent.
    #[test]
    fn chat_worktree_intent_is_additive_and_round_trips() {
        let legacy = json!({
            "id": "c1",
            "deviceId": "d1",
            "archived": false,
            "pinned": false,
            "createdAt": "2026-07-19T12:00:00Z",
        });
        let chat: Chat = serde_json::from_value(legacy).unwrap();
        assert_eq!(chat.worktree, None);

        let mut bound = chat;
        bound.worktree = Some(crate::agent::WorktreeSpec {
            repo_path: "/repo".into(),
            base: "main".into(),
        });
        let value = serde_json::to_value(&bound).unwrap();
        assert_eq!(value["worktree"]["repoPath"], "/repo");
        assert_eq!(value["worktree"]["base"], "main");
        assert_eq!(serde_json::from_value::<Chat>(value).unwrap(), bound);
    }

    /// Update frames published before `managed` existed decode as `false`
    /// (an unmanaged install — availability still reported, apply refused);
    /// the field serializes camelCase and round-trips.
    #[test]
    fn update_managed_flag_is_additive() {
        let legacy = json!({
            "currentVersion": "0.6.2",
            "phase": "idle",
        });
        let status: UpdateStatus = serde_json::from_value(legacy).unwrap();
        assert_eq!(status.current_version, "0.6.2");
        assert!(!status.managed);

        let managed = UpdateStatus {
            managed: true,
            ..status
        };
        let value = serde_json::to_value(&managed).unwrap();
        assert_eq!(value["managed"], true);
        assert_eq!(
            serde_json::from_value::<UpdateStatus>(value).unwrap(),
            managed
        );
    }

    #[test]
    fn goal_state_name_and_steps_are_additive() {
        // Rows stored before the verifier named goals and kept their plan
        // decode with `name: None` and no steps.
        let legacy = json!({
            "text": "ship the login page",
            "status": "active",
            "iteration": 2,
            "noProgress": 0,
            "evalFailures": 0,
            "startedAt": "2026-10-10T00:00:00Z"
        });
        let goal: ChatGoalState = serde_json::from_value(legacy).unwrap();
        assert_eq!(goal.name, None);
        assert!(goal.steps.is_empty());

        let named = ChatGoalState {
            name: Some("Ship the login page".into()),
            steps: vec![
                GoalStep {
                    text: "Build the form".into(),
                    done: true,
                },
                GoalStep {
                    text: "Add tests".into(),
                    done: false,
                },
            ],
            ..goal
        };
        let value = serde_json::to_value(&named).unwrap();
        assert_eq!(value["name"], "Ship the login page");
        assert_eq!(value["steps"][0]["text"], "Build the form");
        assert_eq!(value["steps"][0]["done"], true);
        assert_eq!(value["steps"][1]["done"], false);
        assert_eq!(
            serde_json::from_value::<ChatGoalState>(value).unwrap(),
            named
        );
    }

    #[test]
    fn skill_listing_round_trips_as_camel_case() {
        let listing = SkillListing {
            skills: vec![SkillEntry {
                name: "grill".into(),
                description: "Relentlessly interview a plan.".into(),
                file: "/home/u/.agents/skills/grill/SKILL.md".into(),
                root: SkillRoot::Personal,
                disable_model_invocation: true,
                content: "# Grill\n".into(),
            }],
            shadowed: vec![ShadowedSkillEntry {
                name: "grill".into(),
                file: "/repo/.agents/skills/grill/SKILL.md".into(),
                root: SkillRoot::Holt,
                shadowed_by: SkillRoot::Project,
            }],
            invalid: vec![InvalidSkillEntry {
                file: "/repo/.agents/skills/draft/SKILL.md".into(),
                root: SkillRoot::Project,
                name: None,
                message: "description is required".into(),
            }],
        };
        let value = serde_json::to_value(&listing).unwrap();
        assert_eq!(value["skills"][0]["root"], "personal");
        assert_eq!(value["skills"][0]["disableModelInvocation"], true);
        assert_eq!(value["shadowed"][0]["shadowedBy"], "project");
        assert_eq!(
            value["invalid"][0]["file"],
            "/repo/.agents/skills/draft/SKILL.md"
        );
        assert_eq!(
            serde_json::from_value::<SkillListing>(value).unwrap(),
            listing
        );
    }

    #[test]
    fn checkout_change_request_status_round_trips_all_states_as_camel_case() {
        for (state, encoded_state) in [
            (ChangeRequestState::Open, "open"),
            (ChangeRequestState::Closed, "closed"),
            (ChangeRequestState::Merged, "merged"),
        ] {
            let status = CheckoutChangeRequestStatus {
                checkout_id: "checkout-1".into(),
                device_id: "device-1".into(),
                cwd: "/repo".into(),
                branch: "feature/change".into(),
                change_request: Some(ChangeRequestSummary {
                    provider: "github".into(),
                    number: 90,
                    title: "Model checkout change request status".into(),
                    url: "https://github.com/acme/holt/pull/90".into(),
                    state,
                    base_ref: "main".into(),
                    head_ref: "feature/change".into(),
                }),
                updated_at: Utc.with_ymd_and_hms(2026, 8, 15, 12, 30, 0).unwrap(),
            };

            let value = serde_json::to_value(&status).unwrap();
            assert_eq!(value["checkoutId"], "checkout-1");
            assert_eq!(value["deviceId"], "device-1");
            assert_eq!(value["changeRequest"]["state"], encoded_state);
            assert_eq!(value["changeRequest"]["baseRef"], "main");
            assert_eq!(value["changeRequest"]["headRef"], "feature/change");
            assert_eq!(
                serde_json::from_value::<CheckoutChangeRequestStatus>(value).unwrap(),
                status
            );
        }
    }

    #[test]
    fn checkout_file_diff_text_contract_is_camel_case() {
        let request = GetCheckoutFileDiffTextRequest {
            checkout_id: "checkout".into(),
            cwd: "/repo".into(),
            path: "src/lib.rs".into(),
            mode: "branch".into(),
            base_ref: Some("main".into()),
            chat_id: None,
            commit_sha: Some("deadbeef".into()),
            message_id: Some("m-1".into()),
            diff_checksum: "abc".into(),
        };
        let value = serde_json::to_value(&request).unwrap();
        assert_eq!(value["checkoutId"], "checkout");
        assert_eq!(value["diffChecksum"], "abc");
        assert_eq!(value["commitSha"], "deadbeef");
        assert_eq!(value["messageId"], "m-1");
        assert_eq!(
            serde_json::from_value::<GetCheckoutFileDiffTextRequest>(value).unwrap(),
            request
        );
    }

    #[test]
    fn turn_change_set_contract_is_camel_case_and_tagged() {
        let change_set = TurnChangeSet {
            chat_id: "chat-1".into(),
            message_id: "m-1".into(),
            phase: TurnChangeSetPhase::Final,
            files: vec![TurnFileChange {
                path: "src/new.rs".into(),
                old_path: Some("src/old.rs".into()),
                status: TurnFileChangeStatus::Renamed,
                additions: 3,
                deletions: 1,
                binary: false,
            }],
            additions: 3,
            deletions: 1,
            truncated: false,
            updated_at: Utc::now(),
        };
        let value = serde_json::to_value(TurnChangeSetReply::Captured(change_set.clone())).unwrap();
        assert_eq!(value["state"], "captured");
        assert_eq!(value["chatId"], "chat-1");
        assert_eq!(value["messageId"], "m-1");
        assert_eq!(value["phase"], "final");
        assert_eq!(value["files"][0]["oldPath"], "src/old.rs");
        assert_eq!(value["files"][0]["status"], "renamed");
        assert_eq!(
            serde_json::from_value::<TurnChangeSetReply>(value).unwrap(),
            TurnChangeSetReply::Captured(change_set)
        );

        let unsupported = TurnChangeSetReply::Unsupported {
            reason: "not a work tree".into(),
        };
        let value = serde_json::to_value(&unsupported).unwrap();
        assert_eq!(value["state"], "unsupported");
        assert_eq!(value["reason"], "not a work tree");
        assert_eq!(
            serde_json::from_value::<TurnChangeSetReply>(value).unwrap(),
            unsupported
        );
    }
}
