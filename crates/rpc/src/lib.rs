//! holt-rpc — the typed control plane (UiRpc / ControlRpc) over in-memory
//! string transports.
//!
//! Framing: ndjson envelopes, one JSON object per line, matching the shape of
//! holt's Effect RPC without the Effect runtime:
//!
//! - client → server: `{id, method, params}` to invoke, `{id, cancel: true}` to stop a stream;
//! - server → client: `{id, ok}` / `{id, err}` for unary calls,
//!   `{id, item}`* then `{id, done: true}` (or `{id, err}`) for streams.
//!
//! The server dispatches into an [`RpcService`]; the [`RpcClient`] offers `call` and
//! `subscribe`. Both ends run over any pair of string channels, so the in-memory
//! transport ([`memory_client`]) is the only transport: the UI embeds its engine
//! in-process.

use std::sync::Arc;

use async_trait::async_trait;
use futures::stream::BoxStream;
use serde::{Deserialize, Serialize};

pub mod background;
mod client;
pub mod images;
pub mod mcp;
pub mod orchestration;
pub mod retries;
mod server;
pub mod terminals;
pub mod turns;

pub use client::{RpcClient, RpcSubscription};
pub use server::{request_cancelled, serve_connection};

/// RPC method names — single source of truth for both ends.
/// Each method's behavior is described in its owning subsystem page
/// (docs/subsystems/) or in the doc comment on its constant; a page entry is
/// what makes a method findable, the comment is where params and replies are
/// spelled out.
pub mod methods {
    /// The provider catalog the Settings page renders: one
    /// `holt_proto::Provider` row per provider or organization with its
    /// variants, and each variant's configured state, base URL, and API
    /// dialect. No params. The rows carry no models — that is `ListModels`.
    pub const LIST_PROVIDERS: &str = "ListProviders";
    /// Store a provider's API key: params `{providerId, key}`; replies `{}`,
    /// `BadParams` for an unknown or unsupported provider, or `Failed` when
    /// the store cannot write.
    pub const SAVE_PROVIDER_KEY: &str = "SaveProviderKey";
    /// The raw stored key behind a mask's reveal button: params
    /// `{providerId}` → `{key}`, `null` when none is stored.
    pub const REVEAL_PROVIDER_KEY: &str = "RevealProviderKey";
    /// Forget a provider's stored key: params `{providerId}` → `{}`.
    pub const REMOVE_PROVIDER_KEY: &str = "RemoveProviderKey";
    /// One `GET {baseUrl}/models` against the provider's own endpoint:
    /// params `{providerId}`; the stored key rides the dialect's auth
    /// header and the latency is measured engine-side. The reply is
    /// `{ok, status, latencyMs, modelIds, dialect, error}` where `status`
    /// is `ok` (a listing — possibly empty — came back; this proves the
    /// endpoint, not the key: unauthenticated /models answers 200
    /// regardless), `key_rejected` (HTTP 401/403 — the only verdict that
    /// says the stored key is wrong, and a safe one: every probeable
    /// dialect's auth header matches what probe_models sends), or
    /// `unverifiable` (no transport, 404/5xx, timeout, connect failure,
    /// unparseable body — nothing either way). `dialect` echoes the
    /// probed transport when one resolved. `modelIds` is the raw vendor
    /// listing; the caller filters it against the local catalog.
    pub const PROBE_PROVIDER: &str = "ProbeProvider";
    pub const LIST_MODELS: &str = "ListModels";
    /// The provider's hidden models — id and label rows the Settings page
    /// greys out; the model picker's `ListModels` never includes them.
    pub const LIST_HIDDEN_MODELS: &str = "ListHiddenModels";
    /// Live catalog writes (ADR-three-layer-provider-catalog's top layer). `SaveCustomProvider`
    /// params are `{id, name, baseUrl, defaultApi, headers?}` (upsert);
    /// `SaveModelRecord` params are `{providerId, record}` with `record` a
    /// `holt-core` model record that replaces a same-id entry outright;
    /// a record without `baseUrl` inherits the provider's default endpoint
    /// (custom definition, else catalog entry, else first model).
    /// `SetHiddenModels` params are `{providerId, modelIds}` and
    /// replace the provider's hidden set wholesale.
    pub const SAVE_CUSTOM_PROVIDER: &str = "SaveCustomProvider";
    pub const REMOVE_CUSTOM_PROVIDER: &str = "RemoveCustomProvider";
    /// A custom provider's logo: params `{providerId, data}` with `data`
    /// the base64 of a PNG/JPEG/WebP/GIF or SVG file. The engine stores a
    /// normalized copy (rasters → PNG ≤ 128px; SVG verbatim) that
    /// `ListProviders` inlines as the row's `logo`. Builtin ids are
    /// rejected. `RemoveProviderLogo` params are `{providerId}`.
    pub const SET_PROVIDER_LOGO: &str = "SetProviderLogo";
    pub const REMOVE_PROVIDER_LOGO: &str = "RemoveProviderLogo";
    pub const SAVE_MODEL_RECORD: &str = "SaveModelRecord";
    /// The record the engine serves for `{providerId, modelId}`, whole —
    /// ladder, `compat`, prices — as a form needs it to replace a row
    /// without dropping what it does not show.
    pub const GET_MODEL_RECORD: &str = "GetModelRecord";
    /// What a vendor listing's ids become under the provider
    /// (ADR-fetched-models-adopt-the-catalogs-record). Params
    /// `{providerId, modelIds}`; the reply carries one row per id, in
    /// listing order — `name`, `contextWindow`, `maxTokens`,
    /// `reasoningLevels`, `canTurnOff`, `input`, `cost`, and where the row
    /// stands: `offered` (the provider already offers the id, by the test
    /// `SaveFetchedModels` refuses on), `source` (the catalog's
    /// `provider/model` an adopted id takes), `startsFrom` (the sibling a
    /// new id starts from), `levelsEstimated` with `estimatedFrom`. Saves
    /// nothing: the fetch dialog shows each row its facts first.
    pub const PREVIEW_FETCHED_MODELS: &str = "PreviewFetchedModels";
    /// Files those rows under the provider: params
    /// `{providerId, models: [{id, name?, thinkingLevels?, canTurnOff?,
    /// contextWindow?, maxTokens?, cost?, image?, startsFrom?}]}`. An id
    /// the catalog carries needs only what the user changed; any other needs
    /// its numbers. One commit, or an error with nothing written.
    pub const SAVE_FETCHED_MODELS: &str = "SaveFetchedModels";
    pub const REMOVE_MODEL_RECORD: &str = "RemoveModelRecord";
    pub const SET_HIDDEN_MODELS: &str = "SetHiddenModels";
    /// Drops every user-written catalog entry for one provider — or for all
    /// providers when `providerId` is absent.
    pub const RESET_PROVIDER_CATALOG: &str = "ResetProviderCatalog";
    /// The proposal card's Write (ADR-provider-mode-is-a-chat-mode): params `{chatId, proposalId}`
    /// execute a proposal the chat stored — re-validated against the
    /// current catalog. The agent never applies; this button does.
    pub const APPLY_MODEL_PROPOSAL: &str = "ApplyModelProposal";
    /// Drops one stored proposal (the proposal card's Discard):
    /// params `{chatId, proposalId}`. Nothing is written.
    pub const DISCARD_MODEL_PROPOSAL: &str = "DiscardModelProposal";
    /// Settles the pending Key request (ADR-api-keys-collected-through-key-requests): params
    /// `{chatId, cardId, providerId, destination, key?}`. The card, provider
    /// and destination identify the displayed card; a mismatch with the current
    /// pending request refuses the settle without saving or dismissing it. With `key` the value
    /// is saved to the credential store (never the chat) and a fixed "API key
    /// saved for …" notice is queued as an ordinary user message; without it a
    /// dismissal notice is queued and no credential is written. Either way the
    /// request clears and the reply is `{settled: "saved" | "dismissed",
    /// cardId, providerId, destination}`.
    pub const SETTLE_PROVIDER_KEY_REQUEST: &str = "SettleProviderKeyRequest";
    /// Settles a provider-choice card (ADR-provider-mode-is-a-chat-mode): params `{chatId, cardId,
    /// providerId}`. The card must be pending and offer the id; the card
    /// is stamped chosen and the fixed "Use provider …" message is queued
    /// as an ordinary user message. Reply `{providerId}`.
    pub const SETTLE_PROVIDER_CHOICE: &str = "SettleProviderChoice";
    /// Settles a question card (ADR-ask-user-is-a-question-card): params `{chatId, cardId,
    /// choices}` — one verbatim answer per question, a clicked option or
    /// the typed text. The card must be pending and the count must match;
    /// the card is stamped chosen and the answers are queued as an
    /// ordinary user message (each question restated with its answer).
    /// Reply `{answers}`. With `taskId` (dynamic-orchestration task 21)
    /// `chatId` is the task's root chat and the card is the task's own: the
    /// task must be parked on exactly that question, the answer is
    /// delivered to the task's inbox — never the root chat's queue — and
    /// the reply also carries `{inputId}`. A task not waiting on the card
    /// refuses before anything is stamped.
    pub const SETTLE_QUESTION: &str = "SettleQuestion";
    /// Dismisses a pending question card without answering (ADR-ask-user-is-a-question-card):
    /// params `{chatId, cardId}`. The card is stamped superseded — the
    /// model reads the unanswered card next Turn. Reply `{dismissed:
    /// true}`.
    pub const DISMISS_QUESTION: &str = "DismissQuestion";
    /// The registered API dialect ids (holt-core's compat registry) →
    /// `[String]`. The record form's dialect dropdown reads it — the set
    /// is the engine's, never the UI's.
    pub const LIST_API_DIALECTS: &str = "ListApiDialects";
    /// Engine-owned title-task settings (ADR-automatic-titles-run-outside-pi-hooks). Read takes no params;
    /// save params are `holt_proto::TitleSettings`; both reply with
    /// `holt_proto::TitleSettingsState` (settings + live validation warning).
    /// An empty model id disables automatic titles.
    pub const GET_TITLE_SETTINGS: &str = "GetTitleSettings";
    pub const SAVE_TITLE_SETTINGS: &str = "SaveTitleSettings";
    /// The goal-verifier settings (ADR-goal-mode-verified-loop-at-turn-settle):
    /// the optional separate judge model plus the same missing-credentials
    /// warning shape the title settings carry — a warning never blocks the
    /// loop, the verifier falls back to the chat's own model. Get takes no
    /// params; save params are `holt_proto::GoalSettings` (an empty model id
    /// means the default); both reply `holt_proto::GoalSettingsState`.
    pub const GET_GOAL_SETTINGS: &str = "GetGoalSettings";
    pub const SAVE_GOAL_SETTINGS: &str = "SaveGoalSettings";
    /// Engine-owned web-search settings (ADR-web-tools-full-text-ungated-pluggable-search): the configured search
    /// backends, with at most one active (keyless Exa on a fresh install).
    /// Get takes no params; get, save, set-active, and remove all reply
    /// the masked state `{active, entries, backends, customFile,
    /// customError?}` (each entry `{id, kind, name, apiKeyMasked?}`;
    /// `backends` lists the kinds the picker offers — built-ins, then the
    /// user's `search-backends.json` definitions — each `{id, name,
    /// needsKey}`; `customFile` is that file's path and `customError` why it
    /// is unusable). Save params are `{kind, apiKey?}`: the entry id is the
    /// kind, `apiKey` is required when the kind needs a key, and saving
    /// activates the entry.
    /// Set-active takes `{id}` of an existing entry, or `{id: null}` to turn
    /// web search off while keeping every entry; remove takes `{id}` and,
    /// when it was active, leaves web search off; reveal takes `{id}` and
    /// returns the raw `{key}`. The engine resolves the active entry once
    /// per Turn admission through the adapter table; none active mounts no
    /// `web_search` tool.
    pub const GET_WEB_SEARCH_SETTINGS: &str = "GetWebSearchSettings";
    pub const SAVE_WEB_SEARCH_BACKEND: &str = "SaveWebSearchBackend";
    pub const SET_ACTIVE_WEB_SEARCH_BACKEND: &str = "SetActiveWebSearchBackend";
    pub const REVEAL_WEB_SEARCH_KEY: &str = "RevealWebSearchKey";
    pub const REMOVE_WEB_SEARCH_BACKEND: &str = "RemoveWebSearchBackend";
    pub const GET_MCP_SETTINGS: &str = "GetMcpSettings";
    pub const CONNECT_MCP_PRESET: &str = "ConnectMcpPreset";
    pub const SAVE_MCP_SERVER: &str = "SaveMcpServer";
    pub const UPDATE_MCP_PRESET: &str = "UpdateMcpPreset";
    pub const REMOVE_MCP_SERVER: &str = "RemoveMcpServer";
    /// Probe one MCP server definition: params `{name}` → its status, tool
    /// count and names, or the failure reason — read without disturbing the
    /// live connections.
    pub const TEST_MCP_SERVER: &str = "TestMcpServer";
    /// The composer's slash menu — the commands this backend intercepts
    /// itself (`compact`, `init`, `plan`, `provider`, `goal`, `workflow`), each
    /// `{name, description, inputHint?}`. No params.
    pub const LIST_COMMANDS: &str = "ListCommands";
    /// The skills catalog (ADR-skills-referenced-in-place-from-standard-roots): one fresh scan of the chat's three
    /// skill roots. Params `{cwd?}` — the project root derives from it;
    /// reply `SkillListing` (invocable entries with source root, shadowed
    /// entries, load diagnostics).
    pub const LIST_SKILLS: &str = "ListSkills";
    /// Engine-owned skill-advertisement settings
    /// (ADR-skill-advertisement-opt-out-is-per-skill-device-setting): the
    /// skill names the system prompt's `<available_skills>` block must
    /// omit — manual-only skills stay invocable through `$` and `/`; disabled
    /// skills are refused by the UI. Get takes no params; save params are
    /// `holt_proto::SkillSettings` (both name lists normalized by the engine);
    /// both reply `holt_proto::SkillSettingsState`.
    pub const GET_SKILL_SETTINGS: &str = "GetSkillSettings";
    pub const SAVE_SKILL_SETTINGS: &str = "SaveSkillSettings";
    /// Queue one session command for a chat: params `{chatId, command}`,
    /// where `command` is a `holt_doc::commands::SessionCommandPayload`.
    /// Served: `run` (a prompt send), `steer`, `compact`, `interrupt` —
    /// `{}` once the command is accepted; the queue's state arrives on
    /// `WatchMessageQueue`. Two payloads deserialize but answer `Failed`:
    /// `respondInput` (input responses are not available yet) and
    /// `invokeSkill` (retired by ADR-skill-invocation-is-an-inline-mention —
    /// skills ride ordinary messages as inline `$` mentions; the shape stays
    /// for old command ledgers).
    pub const QUEUE_COMMAND: &str = "QueueCommand";
    /// Per-chat `holt_proto::MessageQueue` snapshots. Params `{chatId}`.
    pub const WATCH_MESSAGE_QUEUE: &str = "WatchMessageQueue";
    /// The chat's usage-ledger view: `holt_proto::ChatUsage` frames (params
    /// `{chatId}`) — the whole-ledger gross token total, the per-kind sums,
    /// the context occupancy of the request the chat would run next, and the
    /// latest main-run model Context for the detailed report. Actual Context
    /// snapshots are memory-only; `PreviewChatContext` builds the fallback
    /// next-request preview when the user opens the report after a restart.
    pub const WATCH_CHAT_USAGE: &str = "WatchChatUsage";
    /// Build and return the read-only next-request Context preview for the
    /// detailed report. Params `{chatId}`; replies `holt_proto::ChatContextSnapshot`.
    /// Either report surface asks for it — the usage card's category rows or
    /// the right-pane tab — and the UI keeps one request in flight per chat.
    /// The preview targets the request the queue runs next — the executing
    /// item first, then the pending head, else the chat's own selection.
    /// `WatchChatUsage` first carries the basic preview (System prompt,
    /// built-in tools, one collapsible Skills group, and History, with the
    /// still-loading MCP servers in `loadingMcpServers`), then the same
    /// preview with independent MCP server groups once initialization
    /// finishes under the per-server single-flight gate.
    pub const PREVIEW_CHAT_CONTEXT: &str = "PreviewChatContext";
    /// The Usage overview's device-level aggregate (one unary reply):
    /// params `{days: 7|30|90}`, replying `holt_proto::UsageStatsReply`.
    /// Merges the live chats' ledgers and the Usage archive — all five
    /// record kinds, deleted chats included — into the deduplicated chat
    /// count with records in range, the six range metrics (the four token
    /// sums, the cache hit rate with cache writes out of the denominator,
    /// active days), per-(provider, model) daily series zero-filled across
    /// the range, the by-model and by-project breakdowns (records with no
    /// resolvable working directory group under the "Deleted chats"
    /// group), and a fixed 365-day local-timezone heatmap independent of
    /// `days`. Strictly read-only and best-effort: a damaged ledger is
    /// skipped, never quarantined.
    pub const USAGE_STATS: &str = "UsageStats";
    /// Live Turn terminal events (ADR-turn-completion-is-an-engine-owned-event): one typed
    /// `holt_rpc::turns::TurnTerminalEvent` per real main-chat Turn,
    /// published only after its Transcript, History, and queue completion
    /// are durably settled. No params, no synthetic initial event, no
    /// persistence or replay across restart — a subscriber sees only Turns
    /// that finish after it subscribed.
    pub const WATCH_TURN_TERMINAL_EVENTS: &str = "WatchTurnTerminalEvents";
    /// Live provider-retry notices: one `holt_rpc::retries::TurnRetryNotice`
    /// each time a chat's live Turn schedules a provider retry (transient
    /// transport/HTTP failure, backoff before the next attempt). Published
    /// from inside the provider retry loop while the Turn is still running.
    /// No params, no synthetic initial event, no persistence or replay — a
    /// subscriber sees only retries scheduled after it subscribed, and a
    /// stale notice is dropped when transcript frames resume.
    pub const WATCH_TURN_RETRY: &str = "WatchTurnRetry";
    /// Skip the current provider-retry backoff without cancelling the Turn.
    /// Params `{chatId}`; replies `{accepted}` — false when the sleep already
    /// ended, so a late click cannot wake a future retry.
    pub const RETRY_TURN_NOW: &str = "RetryTurnNow";
    /// Resume automatic queue execution after Stop, failure, or restart.
    /// Params `{chatId}`; replies with the accepted `MessageQueue` snapshot.
    pub const CONTINUE_MESSAGE_QUEUE: &str = "ContinueMessageQueue";
    /// Edit a pending ordinary message's body: params `{chatId, messageId,
    /// prompt}`; replies with the accepted `MessageQueue` snapshot. Identity,
    /// position, command kind, and the captured model/reasoning are the
    /// queue's — an item that already started fails without mutating it.
    pub const EDIT_QUEUED_MESSAGE: &str = "EditQueuedMessage";
    /// Rewind a chat to just before one user message
    /// (ADR-rewind-to-a-message-is-all-or-nothing): params `{chatId,
    /// messageId}`; replies `holt_proto::RewindReply`. That message, its
    /// Turn, and everything after leave the conversation, and every file
    /// those Turns changed goes back to its bytes before the first of
    /// them. The plan is read-only — a Turn still running keeps running
    /// (the reply's summary fields say the confirm will stop it, delete
    /// the queued items, stop the cut Turns' workflows, and which
    /// background processes stay). All or nothing: any conflict (a file
    /// that moved on, or content never stored) refuses, writes nothing,
    /// and stages nothing. A clean plan is staged in the engine for
    /// `ConfirmRewind`.
    pub const REWIND_TO_MESSAGE: &str = "RewindToMessage";
    /// Apply the exact plan `RewindToMessage` staged: params
    /// `{chatId, planId}`; replies `holt_proto::RewindReply` with `applied`
    /// true. A missing or replaced plan id refuses without applying another
    /// target. Nothing destructive happens before the re-derivation
    /// validates: a still-running or pre-admission Turn is interrupted and
    /// its settle waited out. The independent admission hold then lifts
    /// without rewriting the user's pause. The apply writes the fresh plan
    /// down whole before stopping the cut Turns' workflows and sweeping the
    /// queue. Once the record exists, queue mutations stay fenced until
    /// recovery finishes conversation and files.
    pub const CONFIRM_REWIND: &str = "ConfirmRewind";
    /// Remove a pending ordinary message from the queue: params
    /// `{chatId, messageId}`; replies with the accepted `MessageQueue`
    /// snapshot. Remaining items keep their order; a started item fails
    /// instead of touching the active Turn.
    pub const DELETE_QUEUED_MESSAGE: &str = "DeleteQueuedMessage";
    /// Move a pending message within the queue: params `{chatId,
    /// messageId, beforeId?}` — the moved item is placed immediately before
    /// `beforeId`, or appended when it is absent. Replies with the accepted
    /// `MessageQueue` snapshot. Run-now promotions are folded into the new
    /// row order; a started item fails instead of touching the active Turn.
    pub const REORDER_QUEUED_MESSAGE: &str = "ReorderQueuedMessage";
    /// Resolve a pending confirm-changes Approval (ADR-permission-modes-gate-mutations-no-os-sandbox): params
    /// `{approvalId, verdict}` where verdict is
    /// `holt_proto::ApprovalVerdict` (`{"kind":"allow"}`,
    /// `{"kind":"alwaysAllow"}`, or `{"kind":"deny","note?":"…"}`). The
    /// verdict releases the gate the run is blocked in; unknown ids fail —
    /// an approval resolves once. A task run's approval is keyed to its
    /// task and run (dynamic-orchestration task 21): a request carrying
    /// `taskId` or `runId` is checked against the opening before anything
    /// is consumed, and a mismatch refuses without touching the approval.
    pub const RESOLVE_APPROVAL: &str = "ResolveApproval";
    /// The engine's sticky permission-mode default for NEW chats (ADR-permission-modes-gate-mutations-no-os-sandbox):
    /// `{}` → `{ "mode": <kebab tier> }`. Read-only — the default moves only
    /// through `Mutate setChatPermissionMode`. Lets the new-chat canvas chip
    /// advertise the mode a first send would actually run under.
    pub const GET_PERMISSION_MODE_DEFAULT: &str = "GetPermissionModeDefault";
    /// Plan Mode (ADR-plan-mode-is-an-independent-approval-checkpoint). `EnterPlanMode` / `ExitPlanMode` take
    /// `{chatId}` and reply the chat's `holt_proto::PlanModeState`; both are
    /// idempotent (entering an already-planning chat replies its state).
    /// Entering records the chat's current permission mode for restoration
    /// on approval — the stored mode itself does not move. `GetPlanMode`
    /// (same params) is the pure query. A mid-Turn switch affects only the
    /// next Turn; exiting settles pending approval cards as dismissed.
    pub const ENTER_PLAN_MODE: &str = "EnterPlanMode";
    pub const EXIT_PLAN_MODE: &str = "ExitPlanMode";
    pub const GET_PLAN_MODE: &str = "GetPlanMode";
    /// Goal mode (ADR-goal-mode-verified-loop-at-turn-settle). `CreateGoal` takes
    /// `{chatId, text, messageId?, request?}` and atomically commits an Active
    /// objective and its first Run. `ClearGoal` stops and clears that objective;
    /// `SetGoalPaused` pauses it or enqueues a new Resume generation. Lifecycle
    /// actions accept `expectedGeneration` to reject stale clicks.
    pub const CREATE_GOAL: &str = "CreateGoal";
    pub const CLEAR_GOAL: &str = "ClearGoal";
    pub const SET_GOAL_PAUSED: &str = "SetGoalPaused";
    /// Stop a background workflow run (ADR-workflows-run-scripts-in-the-background-and-report-by-continuation):
    /// params `{chatId, callId}` — the `Workflow` tool call that launched it
    /// → `{stopped}`, false when no such run is live. Its agents stop, no
    /// report is queued, and the run's journal stays for a `resume`.
    pub const STOP_WORKFLOW: &str = "StopWorkflow";
    /// Provider Mode (ADR-provider-mode-is-a-chat-mode). `EnterProviderMode` / `ExitProviderMode`
    /// take `{chatId}` and reply the chat's `holt_proto::ProviderModeState`;
    /// both are idempotent. Entering exits Plan Mode first (and
    /// `EnterPlanMode` exits Provider Mode first). Exiting keeps pending
    /// proposal and key cards writable. `GetProviderMode` is the pure query.
    pub const ENTER_PROVIDER_MODE: &str = "EnterProviderMode";
    pub const EXIT_PROVIDER_MODE: &str = "ExitProviderMode";
    pub const GET_PROVIDER_MODE: &str = "GetProviderMode";
    /// Resolve a submitted plan (ADR-plan-mode-is-an-independent-approval-checkpoint): params `{chatId, verdict,
    /// feedback?}` where verdict is `"approve" | "reject" | "remain"`, and
    /// requires a planning chat with a pending approval card (a
    /// `submit_plan` result, or a folded legacy `<proposed_plan>` block).
    /// Approve exits Plan Mode, restores the entry permission mode, and
    /// enqueues an approval follow-up prompt as an ordinary run — the plan
    /// is already in the conversation History, so the implementation Turn
    /// reads it without injection. Reject keeps the chat planning, and a
    /// non-empty `feedback` is enqueued as the revision's next planning
    /// input. Remain changes nothing but the cards; every path settles the
    /// transcript's pending approval cards together.
    pub const RESOLVE_PLAN_APPROVAL: &str = "ResolvePlanApproval";
    /// User-driven delivery retry for a chat with unadopted queued sends:
    /// fresh chat2 socket, host nudge, drain pass, and a new delivery escort
    /// per pending command. Params `{chatId}`.
    pub const RETRY_DELIVERY: &str = "RetryDelivery";
    /// A chat's transcript stream: params `{chatId}` (a `--sub--` id selects
    /// a subagent's doc). The first frame is a full reset of the persisted
    /// message parts — the fallback too, when a delta would approach the
    /// transcript's size. Every later frame is a delta that may carry
    /// several changes at once: entry upserts (inserted or replaced, each
    /// anchored after a prior one), text-tail appends, and removals, plus
    /// the transcript length to expect once it is applied — a consumer that
    /// lands elsewhere resubscribes.
    pub const WATCH_DOC_MESSAGES: &str = "WatchDocMessages";
    /// Nudge every open subscription to verify liveness NOW (window focus,
    /// app foregrounded). No params; cheap to spam.
    pub const PROBE_SYNC: &str = "ProbeSync";
    /// Pushed edge-connectivity posture (`holt_proto::Connectivity`):
    /// current value first, then every change — the connection pill /
    /// composer-honesty / queued-badge feed. No params.
    pub const WATCH_CONNECTIVITY: &str = "WatchConnectivity";
    pub const WATCH_CHATS: &str = "WatchChats";
    pub const WATCH_DEVICES: &str = "WatchDevices";
    pub const WATCH_SESSIONS: &str = "WatchSessions";
    /// Spaces registry (device+folder pairs) from the workspace doc.
    pub const WATCH_SPACES: &str = "WatchSpaces";
    /// Routines (ADR-routines-fire-in-process-and-coalesce-missed-fires) → `Vec<RoutineView>`, the current list.
    pub const LIST_ROUTINES: &str = "ListRoutines";
    /// Pushed `Vec<RoutineView>`: current value first, then every change.
    pub const WATCH_ROUTINES: &str = "WatchRoutines";
    /// Params `{name, spaceId, prompt, cron | at, timeZone?, config,
    /// checkout?}` → the new `Routine`. `at` (a local date-time) makes it
    /// one-time and must lie ahead. `timeZone` defaults to the device's zone.
    pub const CREATE_ROUTINE: &str = "CreateRoutine";
    /// Params `{routineId, name, spaceId, prompt, cron | at, timeZone?,
    /// config, checkout?}` → the updated `Routine`. Configuration only: run records
    /// and pause state stay, and a changed schedule plans from now.
    pub const UPDATE_ROUTINE: &str = "UpdateRoutine";
    /// Params `{cron | at, timeZone?}` → `{timeZone, fires}`: the next three
    /// fires from now (one for `at`), or `BadParams` naming the invalid cron,
    /// zone, or a time that has passed.
    pub const PREVIEW_ROUTINE_SCHEDULE: &str = "PreviewRoutineSchedule";
    /// Params `{routineId}`. Run chats stay as ordinary Chats.
    pub const DELETE_ROUTINE: &str = "DeleteRoutine";
    /// Params `{routineId, paused}`: pause (reason "user") or resume.
    /// Resuming does not make up fires passed while paused.
    pub const SET_ROUTINE_PAUSED: &str = "SetRoutinePaused";
    /// Fire a Routine once, off schedule. Params `{routineId}` → `{chatId}`,
    /// or `{}` when a run is still live and the fire was skipped.
    pub const RUN_ROUTINE_NOW: &str = "RunRoutineNow";
    /// Entity mutations against the workspace doc.
    /// Params are tagged `{op: createChat|createSpace|renameSpace|deleteSpace|
    /// renameChat|setChatArchived|setChatPinned|deleteChat|renameDevice|markChatSeen|
    /// setChatConfig|setChatPermissionMode, …}`. `setChatPermissionMode`
    /// takes `{chatId, mode}` with the ADR-permission-modes-gate-mutations-no-os-sandbox kebab-case tiers.
    pub const MUTATE: &str = "Mutate";
    /// This engine's identity → `{deviceId}`.
    pub const LOCAL_DEVICE: &str = "LocalDevice";
    /// This engine runtime's fixed device and workspace identity.
    pub const ENGINE_INFO: &str = "EngineInfo";
    /// Readiness barrier for the engine runtime. The call completes once stores
    /// and journals are assembled, or fails with the assembly error.
    pub const ENGINE_READY: &str = "EngineReady";
    /// Ask a headless IPC owner to drain its runtime and exit successfully.
    /// Headed IPC owners do not implement this method: closing another app's
    /// engine behind its windows would leave that process unusable.
    pub const STOP_ENGINE: &str = "StopEngine";
    /// The auth-state watch: one `SignedOut` frame, then open and silent —
    /// the local engine has no account. No params.
    pub const AUTH_STATUS: &str = "AuthStatus";
    // AuthRpc mutations.
    pub const SIGN_IN: &str = "SignIn";
    pub const SIGN_IN_HEADLESS: &str = "SignInHeadless";
    pub const COMPLETE_SIGN_IN: &str = "CompleteSignIn";
    pub const SIGN_OUT: &str = "SignOut";
    pub const LIST_ORGS: &str = "ListOrgs";
    pub const CREATE_ORG: &str = "CreateOrg";
    pub const SELECT_ORG: &str = "SelectOrg";
    /// One-time local→synced profile import: what's importable (unary).
    pub const LOCAL_IMPORT_STATUS: &str = "LocalImportStatus";
    /// One-time local→synced profile import: run it (stream of progress items).
    pub const IMPORT_LOCAL_WORKSPACE: &str = "ImportLocalWorkspace";
    // Repos / worktrees / folders (ControlRpc, relay-forwardable).
    pub const LIST_REPOS: &str = "ListRepos";
    pub const ADD_REPO: &str = "AddRepo";
    pub const CLONE_REPO: &str = "CloneRepo";
    pub const CREATE_REPO: &str = "CreateRepo";
    pub const LIST_BRANCHES: &str = "ListBranches";
    pub const LIST_REFS: &str = "ListRefs";
    pub const LIST_GIT_HISTORY: &str = "ListGitHistory";
    /// Update remote-tracking refs without changing HEAD, the index, or files.
    pub const FETCH_ALL: &str = "FetchAll";
    pub const SWITCH_REF: &str = "SwitchRef";
    /// Create a branch and check it out (`checkout -b` semantics): params
    /// `{repoPath, name, baseRef?}`. Base defaults to the current HEAD; the
    /// optional base ref is contract headroom (the v1 UI input is name-only).
    /// Invalid or already-existing names are rejected with git's message;
    /// the checkout obeys the same safe-checkout rules as `SwitchRef`.
    pub const CREATE_BRANCH: &str = "CreateBranch";
    pub const LIST_FOLDERS: &str = "ListFolders";
    /// The device's browse roots: home plus mounted drives/volumes.
    pub const LIST_DRIVES: &str = "ListDrives";
    /// Fuzzy relative-path search rooted in a known chat or space checkout.
    pub const SEARCH_FILES: &str = "SearchFiles";
    /// One directory level of a Space's working directory (File sidebar).
    /// Params `{chatId?|spaceId?, path?}` — exactly one selector; `path`
    /// (absolute, from a prior listing) defaults to the root. Reply
    /// `WorkspaceListing`: directories first, hidden entries included,
    /// `.git` excluded, symlink kinds resolved against the root, `truncated`
    /// when the per-directory cap was hit. Root containment is enforced
    /// engine-side on every request.
    pub const LIST_WORKSPACE_ENTRIES: &str = "ListWorkspaceEntries";
    /// Bounded text read for the File sidebar's editor. Params
    /// `{chatId?|spaceId?, path}`; reply `WorkspaceFileRead` carries editable
    /// UTF-8 `text` (≤ 2 MiB) plus BOM / line-ending facts and an opaque disk
    /// `version` token, or an `unsupportedReason` for oversized, non-UTF-8,
    /// and binary files. Outside-root and `.git` targets fail.
    pub const READ_WORKSPACE_FILE: &str = "ReadWorkspaceFile";
    /// Bounded image read for the File sidebar's image tabs (ticket 08).
    /// Params `{chatId?|spaceId?, path}`; reply `WorkspaceImageData` carries
    /// the engine-resolved canonical `path` plus sniffed `mimeType` and
    /// base64 `data` under the same limits as `ReadImage`. Unlike
    /// `ReadImage`, the target is fenced behind the selector's root —
    /// root containment, `.git` exclusion, and symlink boundaries are judged
    /// on the resolved landing path, engine-side, before any bytes move.
    pub const READ_WORKSPACE_IMAGE: &str = "ReadWorkspaceImage";
    /// Save a text file (File sidebar editor). Params `{chatId?|spaceId?,
    /// path, text, version, bom}` — `version` is the token from the read the
    /// draft is based on and `bom` reproduces the original byte order mark.
    /// Reply `WorkspaceFileSave`: `saved` with the new version token, or
    /// `versionConflict` with the disk token (nothing was written; the
    /// draft is untouched). Missing files are NOT silently recreated;
    /// outside-root and `.git` targets fail. The write is atomic
    /// (same-directory temp + rename) and preserves existing permissions.
    pub const SAVE_WORKSPACE_FILE: &str = "SaveWorkspaceFile";
    /// Save As for the File sidebar: params `{chatId|spaceId, path, text,
    /// bom}` create a NEW file at `path` (inside the root, existing parent,
    /// never overwriting an existing name, never touching the original
    /// file); replies `WorkspaceFileSave` with the new version token.
    pub const WRITE_WORKSPACE_FILE_AS: &str = "WriteWorkspaceFileAs";
    /// Coalesced filesystem-change stream under a chat/space root (File
    /// sidebar live refresh). Params `{chatId|spaceId}`; each reply is a
    /// `WorkspaceWatchFrame` of changed absolute paths after a ~200ms quiet
    /// window. The stream ends when the UI drops it.
    pub const WATCH_WORKSPACE_ENTRIES: &str = "WatchWorkspaceEntries";
    /// Working-tree Git status stream for the File sidebar's decorations
    /// (ticket 10). Params `{chatId?|spaceId?}` — exactly one selector; the
    /// first reply is the current `WorkspaceGitStatus` snapshot, then a
    /// fresh snapshot after each change (edits, staging, branch switches,
    /// external writes) once a ~200ms quiet window passes. Status is
    /// computed fresh against the live working tree — never inherited from
    /// a checkout-diff scope. Untracked and ignored directories are
    /// reported whole, so a large ignored directory costs one entry. A
    /// non-Git root replies `{workdir: null}` — no decorations, no error.
    /// The stream ends when the UI drops it.
    pub const WATCH_WORKSPACE_GIT_STATUS: &str = "WatchWorkspaceGitStatus";
    /// Create a file or directory under an existing in-root parent (File
    /// sidebar, ticket 06). Params `{chatId|spaceId, parentPath?, name,
    /// isDir}`; collisions refuse, `.git`/escapes never land.
    pub const CREATE_WORKSPACE_ENTRY: &str = "CreateWorkspaceEntry";
    /// Rename an entry in place (same directory, new name). Params
    /// `{chatId|spaceId, path, newName}`; renames a symlink entry itself;
    /// collisions refuse; replies with the destination path.
    pub const RENAME_WORKSPACE_ENTRY: &str = "RenameWorkspaceEntry";
    /// Move an entry into an existing in-root directory (cut/paste, ticket
    /// 07). Params `{chatId|spaceId, path, destinationDirectory}` — the
    /// entry keeps its name; `destinationDirectory` may be empty for the
    /// root. Outside-root, `.git`, collisions, pasting into the entry's own
    /// subtree, and no-op pastes refuse; a move is one rename — never a
    /// copy/delete pair. Replies with the destination path.
    pub const MOVE_WORKSPACE_ENTRY: &str = "MoveWorkspaceEntry";
    /// Move an entry to the operating system's trash (ticket 07). Params
    /// `{chatId|spaceId, path}`; acts on a symlink entry itself, target
    /// untouched. A trash that is unavailable or refuses fails — there is
    /// no permanent-delete fallback, so a failure leaves the entry in
    /// place. Replies `{}`.
    pub const TRASH_WORKSPACE_ENTRY: &str = "TrashWorkspaceEntry";
    pub const CREATE_WORKTREE: &str = "CreateWorktree";
    pub const DELETE_WORKTREE: &str = "DeleteWorktree";
    // Terminals (ControlRpc, relay-forwardable; SubscribeTerminal streams).
    pub const OPEN_TERMINAL: &str = "OpenTerminal";
    pub const SUBSCRIBE_TERMINAL: &str = "SubscribeTerminal";
    pub const WRITE_TERMINAL: &str = "WriteTerminal";
    pub const RESIZE_TERMINAL: &str = "ResizeTerminal";
    pub const CLOSE_TERMINAL: &str = "CloseTerminal";
    /// All retained terminal sessions, including exited ones.
    pub const LIST_TERMINALS: &str = "ListTerminals";
    /// End and release all terminals; used after window-close confirmation.
    pub const CLOSE_ALL_TERMINALS: &str = "CloseAllTerminals";
    // Agent background processes (ADR-background-processes-are-chat-owned). List/watch
    // reply `Vec<holt_rpc::background::BackgroundProcessStatus>` — every
    // chat's processes, running and exited-retained; the UI filters by the
    // selected chat. `SubscribeBackgroundProcess` streams the same
    // `TerminalEvent` log contract terminals serve (replay from `afterSeq`,
    // `Gap` on eviction, `Exit` last). Kill is TERM→KILL on the whole
    // process group. Remove/clear drop EXITED entries only (a running one
    // refuses) — an exited process stays listed until the user clears it.
    pub const LIST_BACKGROUND_PROCESSES: &str = "ListBackgroundProcesses";
    pub const WATCH_BACKGROUND_PROCESSES: &str = "WatchBackgroundProcesses";
    pub const SUBSCRIBE_BACKGROUND_PROCESS: &str = "SubscribeBackgroundProcess";
    pub const KILL_BACKGROUND_PROCESS: &str = "KillBackgroundProcess";
    pub const REMOVE_BACKGROUND_PROCESS: &str = "RemoveBackgroundProcess";
    pub const CLEAR_EXITED_BACKGROUND_PROCESSES: &str = "ClearExitedBackgroundProcesses";
    /// Checkout-diff stream for the target device's chats (DataRpc,
    /// relay-forwardable — diffs are produced where the checkout lives).
    pub const WATCH_CHECKOUT_DIFFS: &str = "WatchCheckoutDiffs";
    /// Current pull request for one checkout, resolved on the checkout's host
    /// device. The local engine has no data for it: the stream opens and
    /// never emits.
    pub const WATCH_CHECKOUT_CHANGE_REQUEST: &str = "WatchCheckoutChangeRequest";
    pub const GET_CHECKOUT_DIFF: &str = "GetCheckoutDiff";
    pub const GET_CHECKOUT_FILE_DIFF_TEXT: &str = "GetCheckoutFileDiffText";
    /// The current main-chat Turn's change set (ADR-turn-change-sets-and-review): the net Git
    /// change between the Turn's admission baseline and its live or final
    /// working tree. Params `{chatId}`; replies `holt_proto::TurnChangeSetReply`
    /// — an explicit `unsupported` for a non-Git working directory, otherwise
    /// the change set with its `live` / `final` phase. No Turn recorded yet is
    /// an error, exactly like the turn diff scope.
    pub const GET_TURN_CHANGE_SET: &str = "GetTurnChangeSet";
    /// Live Turn change-set stream (ADR-turn-change-sets-and-review): params `{chatId}`; the first
    /// frame is the current set, then one frame per debounced working-tree
    /// change and one when the Turn settles (`final`). Stays open across
    /// Turns until the UI drops it. A non-Git root streams a single
    /// `unsupported` frame and ends.
    pub const WATCH_TURN_CHANGE_SET: &str = "WatchTurnChangeSet";
    /// Restore a settled Turn's files to their pre-Turn content (plain file
    /// I/O over the persisted record, no Git). Params `{chatId, messageId,
    /// paths?, dryRun?}` — empty `paths` means the whole set; replies
    /// `holt_proto::TurnRestoreReply`. A file is written only while its
    /// current content still hashes to the record's `newContentHash`.
    pub const RESTORE_TURN_CHANGES: &str = "RestoreTurnChanges";
    /// Continue one finished ordinary child call into its task
    /// (dynamic-orchestration §3.8): params
    /// `holt_rpc::orchestration::CreateChatTaskRequest` — chatId, requestId,
    /// a `legacyChild` source, the first message, and the model pieces. The
    /// engine verifies the record's role from the chat's own call records
    /// (a submitted role mints nothing) and finds or creates the ONE task
    /// the document continues into — concurrent first creates land on the
    /// same taskId, and the first send is deduplicated by requestId. The
    /// `root` source opens a side chat on the main chat's captured context
    /// (dynamic-orchestration task 13); the `task` source opens a new task
    /// from another task of the SAME root (task 25) — the source's own
    /// conversation is captured, never the background it inherited, and
    /// every fresh requestId mints a new peer. Reply `CreateChatTaskReply`
    /// (taskId, created, revision, source boundary with its notices).
    /// `SendChatMessage` (dynamic-orchestration §3.4/§3.8, task 30):
    /// params `holt_rpc::orchestration::SendChatMessageRequest` — chatId,
    /// requestId, and the original ordinary RunRequest. The engine records
    /// one destination per requestId under the root's send record and
    /// either hands the request to the original queue or runs the main
    /// agent's independent short reply (never waiting for the main
    /// execution lock or task slots). Only ordinary requests are accepted;
    /// a scripted authorization is refused. Reply
    /// `SendChatMessageReply` (message id, destination, optional timeline
    /// record id).
    pub const SEND_CHAT_MESSAGE: &str = "SendChatMessage";
    pub const CREATE_CHAT_TASK: &str = "CreateChatTask";
    /// One task or collection command (dynamic-orchestration §3.8): params
    /// `holt_rpc::orchestration::ChatTaskCommandRequest` — the tagged action
    /// names its target kind, so a mixed target cannot be spelled. Served on
    /// one task: `send` (a requestId-deduplicated supplement; on a task
    /// waiting for the user's check it is the user's "keep revising" and
    /// queues a rework pass — task 24), `stop`, `continue`,
    /// `archive`/`unarchive`, `markRead`, `share`, `resolveConflict` (task
    /// 22: a ruling on one of the task's undecided write conflicts —
    /// `conflictId`, `keepTheirs`/`takeMine`, an optional `note`; decided
    /// once, and "take mine" is checked against the file before anything
    /// moves), `acceptCheck` (task 24: the user accepts a managed task's
    /// finished work; the check closes as passed), and `recheck` (re-run
    /// the independent review on current evidence) — each but `markRead`
    /// refusing an expired `targetRevision` with the `staleTask` code. On
    /// the collection: `setParallelRuns` and `overallCheck` (the frozen
    /// overall-check report). Reply
    /// `ChatTaskCommandReply` (the record's summary, plus the send's input
    /// id, the share's landing, or the ruling's outcome). A dropped
    /// connection does not undo an accepted command.
    pub const COMMAND_CHAT_TASK: &str = "CommandChatTask";
    /// A chat's task-collection stream (dynamic-orchestration §3.8): params
    /// `{chatId}`; `holt_rpc::orchestration::TaskListFrame` — the full
    /// snapshot first, then a refreshed frame (next `seq`) per change to the
    /// collection, to the chat's finished-child records, the root's
    /// conflict ledger, or the main-timeline index. Each row carries the
    /// record's summary and its ledger-attributed spend; `timeline` carries
    /// metadata-only busy-reply/report rows (bodies read by
    /// `GetTaskReport`); `continuable` lists the ended child documents
    /// the chat can continue, with the bound taskId where one exists —
    /// references only, never the old message bodies; `conflicts` (task 22)
    /// carries the root's undecided write conflicts as decision cards, short
    /// text and references only. Dropping the subscription changes nothing
    /// that runs.
    pub const WATCH_CHAT_TASKS: &str = "WatchChatTasks";
    /// One task's message stream (dynamic-orchestration §3.8): params
    /// `{chatId, taskId}` — the task must belong to the chat. The frames
    /// reuse the transcript watch contract: a full reset first, then
    /// per-entry deltas with stable ids; a continued legacy child's finished
    /// document rides as the read-only prefix. Read-only over the task's own
    /// documents — dropping the subscription never cancels a run.
    pub const WATCH_TASK_MESSAGES: &str = "WatchTaskMessages";
    /// `GetTaskReport` (dynamic-orchestration §3.8, task 32/37): params
    /// `holt_rpc::orchestration::GetTaskReportRequest` — chatId with a
    /// reportId or a main-timeline recordId. Returns the stored report
    /// (verdict, verification, limits, visible evidence refs, usage) or the
    /// record's busy Q&A body, only when it belongs to this root. Cross-root
    /// ids are refused.
    pub const GET_TASK_REPORT: &str = "GetTaskReport";

    // Agent accounts (ControlRpc, relay-forwardable — CLI logins are per-device).
    // Uploads / attachments (ControlRpc, relay-forwardable — target the chat's host device).
    pub const UPLOAD_CHUNK: &str = "UploadChunk";
    pub const UPLOAD_COMMIT: &str = "UploadCommit";
    pub const READ_ATTACHMENT_CHUNK: &str = "ReadAttachmentChunk";
    // Local images: bounded preview reads, pasted-image staging (Managed
    // image), and draft-chip release. Not the legacy upload flow — these are
    // served contracts over live local paths; see engine/src/images.rs.
    /// `{ path }` → `{ mimeType, data }` (base64 bytes, byte-limited, sniffed).
    pub const READ_IMAGE: &str = "ReadImage";
    /// `{ data }` (base64 pasted bytes) → `{ path, mimeType }`; durable before
    /// the reply, so a queue acceptance that follows is already covered.
    pub const STAGE_IMAGE: &str = "StageImage";
    /// `{ path }` → `{ released }`; managed paths only, and only when no
    /// durable store still references the file.
    pub const RELEASE_IMAGE: &str = "ReleaseImage";
    /// Lazy full-tool-output fetch from the R2 sidecar by doc-resident ref
    /// (chat2-sync A3). Edge-direct from any device — never relay-forwarded.
    pub const FETCH_TOOL_BLOB: &str = "FetchToolBlob";
    // Updates (ControlRpc, relay-forwardable — a device reports/applies its own
    // binary's update). Stream: current UpdateStatus, then every change.
    pub const UPDATE_STATUS: &str = "UpdateStatus";
    /// Run one availability check right now and reply with the UpdateStatus
    /// after that round completes (the same state also publishes on the
    /// UpdateStatus stream). A round that could not reach the release
    /// metadata fails the call instead — an `available: null` reply alone
    /// cannot tell "nothing newer" from "could not ask". A
    /// `HOLT_FAKE_UPDATE` debug install answers immediately without
    /// checking.
    pub const CHECK_UPDATE: &str = "CheckUpdate";
    /// Download + apply the newest release on the target device (managed
    /// installs only: the binary is replaced in place, and restarting
    /// onto it is the UI's job).
    pub const APPLY_UPDATE: &str = "ApplyUpdate";
    /// Abort an `ApplyUpdate` still downloading; a no-op once it installs.
    pub const CANCEL_UPDATE: &str = "CancelUpdate";
}

#[derive(Debug, thiserror::Error)]
pub enum RpcError {
    #[error("unknown method: {0}")]
    UnknownMethod(String),
    #[error("bad params: {0}")]
    BadParams(String),
    #[error("{0}")]
    Failed(String),
    /// A failure whose kind a client must branch on: the machine-readable
    /// [`RpcErrorCode`] rides the wire beside the human-readable message, so
    /// classification never parses the Display text.
    #[error("{message}")]
    Coded { code: RpcErrorCode, message: String },
    #[error("transport: {0}")]
    Transport(String),
    #[error("connection closed")]
    Closed,
}

impl RpcError {
    /// The machine-readable kind, for errors that carry one.
    pub fn code(&self) -> Option<RpcErrorCode> {
        match self {
            RpcError::UnknownMethod(_) => Some(RpcErrorCode::UnknownMethod),
            RpcError::Coded { code, .. } => Some(*code),
            _ => None,
        }
    }
}

/// Machine-readable failure kinds that ride the wire frame beside the error
/// text ([`ServerFrame::err_code`]). Wire names are stable strings: an
/// unknown name parses to `None` and the text still arrives, so a newer
/// server never breaks an older client's frame decoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpcErrorCode {
    UnknownMethod,
    /// A turn-diff scope on a chat whose Turn has no recorded baseline
    /// (never ran, engine restarted).
    NoTurnRecorded,
    /// A stored model proposal whose touched providers moved before the
    /// Write button executed (ADR-model-setup-applies-stored-proposals's staleness gate).
    ProposalStale,
    /// Starting or resuming a goal requires an explicitly continued queue.
    QueuePaused,
    McpNameConflict,
    StaleInstallation,
    /// A task command whose `targetRevision` no longer matches the record —
    /// the caller's view was built from an older requirements version.
    StaleTask,
    /// Reserved for a declared action the current engine does not serve.
    UnsupportedAction,
}

impl RpcErrorCode {
    pub const fn wire_name(self) -> &'static str {
        match self {
            RpcErrorCode::UnknownMethod => "unknownMethod",
            RpcErrorCode::NoTurnRecorded => "noTurnRecorded",
            RpcErrorCode::ProposalStale => "proposalStale",
            RpcErrorCode::QueuePaused => "queuePaused",
            RpcErrorCode::McpNameConflict => "nameConflict",
            RpcErrorCode::StaleInstallation => "staleInstallation",
            RpcErrorCode::StaleTask => "staleTask",
            RpcErrorCode::UnsupportedAction => "unsupportedAction",
        }
    }

    /// Lenient parse: an unknown wire name is `None`, never an error.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "unknownMethod" => Some(RpcErrorCode::UnknownMethod),
            "noTurnRecorded" => Some(RpcErrorCode::NoTurnRecorded),
            "proposalStale" => Some(RpcErrorCode::ProposalStale),
            "queuePaused" => Some(RpcErrorCode::QueuePaused),
            "nameConflict" => Some(RpcErrorCode::McpNameConflict),
            "staleInstallation" => Some(RpcErrorCode::StaleInstallation),
            "staleTask" => Some(RpcErrorCode::StaleTask),
            "unsupportedAction" => Some(RpcErrorCode::UnsupportedAction),
            _ => None,
        }
    }
}

/// A client-originated frame.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientFrame {
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub params: serde_json::Value,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancel: bool,
}

/// A server-originated frame. Exactly one of `ok` / `err` / `item` / `done` is meaningful.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ServerFrame {
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ok: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub err: Option<String>,
    /// The failing call's [`RpcErrorCode`] wire name, when it carries one —
    /// classification without parsing `err`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub err_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub done: bool,
}

/// What a service returns for one invocation.
pub enum RpcReply {
    /// Unary response — sent as `{id, ok}`.
    Value(serde_json::Value),
    /// Stream — each item sent as `{id, item}`, then `{id, done: true}` when it ends.
    Stream(BoxStream<'static, serde_json::Value>),
}

impl RpcReply {
    /// Serialize a value into a unary reply.
    pub fn value<T: Serialize>(value: &T) -> Result<Self, RpcError> {
        serde_json::to_value(value)
            .map(RpcReply::Value)
            .map_err(|e| RpcError::Failed(format!("serialize response: {e}")))
    }
}

/// Server-side dispatch: one implementation serves every transport.
#[async_trait]
pub trait RpcService: Send + Sync + 'static {
    async fn handle(&self, method: &str, params: serde_json::Value) -> Result<RpcReply, RpcError>;
}

/// Deserialize typed params out of the envelope's `params` value.
pub fn parse_params<T: serde::de::DeserializeOwned>(
    params: serde_json::Value,
) -> Result<T, RpcError> {
    serde_json::from_value(params).map_err(|e| RpcError::BadParams(e.to_string()))
}

/// Spawn an in-memory server for `service` and return a connected client.
/// Same envelopes, same dispatch loop as the WebSocket path — the in-process UI
/// transport.
pub fn memory_client(service: Arc<dyn RpcService>) -> RpcClient {
    let (client_out, server_in) = tokio::sync::mpsc::channel::<String>(256);
    let (server_out, client_in) = tokio::sync::mpsc::channel::<String>(256);
    tokio::spawn(serve_connection(service, server_out, server_in));
    RpcClient::new(client_out, client_in)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use std::sync::Mutex;

    struct TestService;

    struct CancelAwareService {
        dropped: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    }

    struct DropSignal(Option<tokio::sync::oneshot::Sender<()>>);

    impl Drop for DropSignal {
        fn drop(&mut self) {
            if let Some(dropped) = self.0.take() {
                let _ = dropped.send(());
            }
        }
    }

    #[async_trait]
    impl RpcService for CancelAwareService {
        async fn handle(
            &self,
            method: &str,
            _params: serde_json::Value,
        ) -> Result<RpcReply, RpcError> {
            if method != methods::WATCH_CHECKOUT_CHANGE_REQUEST {
                return Err(RpcError::UnknownMethod(method.into()));
            }
            let guard = DropSignal(self.dropped.lock().unwrap().take());
            let stream = futures::stream::unfold(guard, |guard| async move {
                let item = std::future::pending::<Option<(serde_json::Value, DropSignal)>>().await;
                drop(guard);
                item
            });
            Ok(RpcReply::Stream(stream.boxed()))
        }
    }

    #[async_trait]
    impl RpcService for TestService {
        async fn handle(
            &self,
            method: &str,
            params: serde_json::Value,
        ) -> Result<RpcReply, RpcError> {
            match method {
                "Echo" => Ok(RpcReply::Value(params)),
                "Count" => {
                    let n = params.get("n").and_then(|v| v.as_u64()).unwrap_or(0);
                    Ok(RpcReply::Stream(
                        futures::stream::iter((0..n).map(|i| serde_json::json!(i))).boxed(),
                    ))
                }
                "Never" => Ok(RpcReply::Stream(futures::stream::pending().boxed())),
                "Boom" => Err(RpcError::Failed("boom".into())),
                "CodedBoom" => Err(RpcError::Coded {
                    code: RpcErrorCode::NoTurnRecorded,
                    message: "no turn recorded for this chat yet".into(),
                }),
                other => Err(RpcError::UnknownMethod(other.into())),
            }
        }
    }

    #[tokio::test]
    async fn memory_call_stream_and_error() {
        let client = memory_client(Arc::new(TestService));

        let echoed = client
            .call("Echo", serde_json::json!({"x": 1}))
            .await
            .unwrap();
        assert_eq!(echoed, serde_json::json!({"x": 1}));

        let mut items = client
            .subscribe("Count", serde_json::json!({"n": 3}))
            .await
            .unwrap();
        let mut seen = Vec::new();
        while let Some(v) = items.recv().await {
            seen.push(v);
        }
        assert_eq!(
            seen,
            vec![
                serde_json::json!(0),
                serde_json::json!(1),
                serde_json::json!(2)
            ]
        );

        let err = client
            .call("Boom", serde_json::Value::Null)
            .await
            .unwrap_err();
        assert!(matches!(err, RpcError::Failed(m) if m == "boom"));
    }

    #[tokio::test]
    async fn ordinary_streams_distinguish_error_empty_and_disconnect() {
        let client = memory_client(Arc::new(TestService));
        let mut failed = client
            .subscribe("Boom", serde_json::Value::Null)
            .await
            .unwrap();
        assert!(
            matches!(failed.recv_result().await, Err(RpcError::Failed(message)) if message == "boom")
        );
        let mut empty = client
            .subscribe("Count", serde_json::json!({"n":0}))
            .await
            .unwrap();
        assert_eq!(empty.recv_result().await.unwrap(), None);
        let mut disconnected = client
            .subscribe("Never", serde_json::Value::Null)
            .await
            .unwrap();
        drop(client);
        assert!(matches!(
            disconnected.recv_result().await,
            Err(RpcError::Closed)
        ));
    }

    #[tokio::test]
    async fn coded_errors_round_trip_with_their_code() {
        let client = memory_client(Arc::new(TestService));

        let err = client
            .call("CodedBoom", serde_json::Value::Null)
            .await
            .unwrap_err();
        assert_eq!(err.code(), Some(RpcErrorCode::NoTurnRecorded));
        assert_eq!(err.to_string(), "no turn recorded for this chat yet");

        // UnknownMethod keeps its typed shape (method included) without
        // relying on the Display prefix alone.
        let err = client
            .call("Future", serde_json::Value::Null)
            .await
            .unwrap_err();
        assert!(matches!(err, RpcError::UnknownMethod(method) if method == "Future"));
    }

    #[tokio::test]
    async fn wire_error_decodes_codes_and_tolerates_unknown_names() {
        use crate::client::wire_error;

        assert!(matches!(
            wire_error(
                "no turn recorded for this chat yet".into(),
                Some("noTurnRecorded".into())
            ),
            RpcError::Coded {
                code: RpcErrorCode::NoTurnRecorded,
                ..
            }
        ));
        // An unknown code from a newer server degrades to the plain error —
        // and never to the legacy prefix, which speaks only for peers that
        // predate the code field.
        assert!(matches!(
            wire_error("something new".into(), Some("brandNewKind".into())),
            RpcError::Failed(message) if message == "something new"
        ));
        assert!(matches!(
            wire_error("unknown method: ListFolders".into(), Some("brandNewKind".into())),
            RpcError::Failed(message) if message == "unknown method: ListFolders"
        ));
        // A code-less frame from an older server still classifies the
        // legacy prefix.
        assert!(matches!(
            wire_error("unknown method: ListFolders".into(), None),
            RpcError::UnknownMethod(method) if method == "ListFolders"
        ));
    }

    #[tokio::test]
    async fn checked_stream_acknowledges_support_and_preserves_unknown_method() {
        let client = memory_client(Arc::new(TestService));

        let mut items = client
            .subscribe_checked("Count", serde_json::json!({"n": 1}))
            .await
            .unwrap();
        assert_eq!(items.recv().await, Some(serde_json::json!(0)));
        assert_eq!(items.recv().await, None);

        let error = match client
            .subscribe_checked("FutureStream", serde_json::Value::Null)
            .await
        {
            Ok(_) => panic!("old service must reject unknown stream"),
            Err(error) => error,
        };
        assert!(matches!(error, RpcError::UnknownMethod(method) if method == "FutureStream"));
    }

    #[tokio::test]
    async fn dropping_checked_subscription_cancels_pending_server_stream() {
        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
        let client = memory_client(Arc::new(CancelAwareService {
            dropped: Mutex::new(Some(dropped_tx)),
        }));
        let stream = client
            .subscribe_checked(
                methods::WATCH_CHECKOUT_CHANGE_REQUEST,
                serde_json::Value::Null,
            )
            .await
            .unwrap();

        drop(stream);

        tokio::time::timeout(std::time::Duration::from_secs(1), dropped_rx)
            .await
            .expect("server stream cancelled")
            .expect("drop signal");
    }

    /// Yields one item, then idles forever holding a drop signal. A plain
    /// subscription has no readiness handshake, so the first item is how a
    /// test knows the server's stream exists before it drops the receiver.
    struct IdleAfterFirst(Mutex<Option<tokio::sync::oneshot::Sender<()>>>);

    #[async_trait]
    impl RpcService for IdleAfterFirst {
        async fn handle(
            &self,
            method: &str,
            _params: serde_json::Value,
        ) -> Result<RpcReply, RpcError> {
            if method != "Idle" {
                return Err(RpcError::UnknownMethod(method.into()));
            }
            let guard = DropSignal(self.0.lock().unwrap().take());
            let stream = futures::stream::unfold((guard, false), |(guard, started)| async move {
                if started {
                    std::future::pending::<()>().await;
                }
                Some((serde_json::json!({ "started": started }), (guard, true)))
            });
            Ok(RpcReply::Stream(stream.boxed()))
        }
    }

    #[tokio::test]
    async fn dropping_a_plain_subscription_cancels_an_idle_server_stream_at_once() {
        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
        let client = memory_client(Arc::new(IdleAfterFirst(Mutex::new(Some(dropped_tx)))));
        let mut stream = client
            .subscribe("Idle", serde_json::Value::Null)
            .await
            .unwrap();
        stream
            .recv()
            .await
            .expect("the server's stream is under way");

        drop(stream);

        // No further item ever crosses this stream, so a cancellation that
        // waited for the connection reader to find the dead channel on the
        // next one would never come.
        tokio::time::timeout(std::time::Duration::from_secs(1), dropped_rx)
            .await
            .expect("server stream cancelled at once")
            .expect("drop signal");
    }

    /// A cancel must depend neither on where the subscriber is released nor
    /// on room in the outbound queue. With that queue full, the subscription
    /// is dropped off the runtime — no ambient handle to spawn a resend on —
    /// and the server, once it drains the queue, still receives the cancel.
    #[test]
    fn a_cancel_survives_a_full_queue_and_a_drop_outside_the_runtime() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // The wire's reading end stays unread until the test says otherwise.
        let (outbound, wire) = tokio::sync::mpsc::channel::<String>(256);
        let (server_out, replies) = tokio::sync::mpsc::channel::<String>(64);
        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
        let service = Arc::new(CancelAwareService {
            dropped: Mutex::new(Some(dropped_tx)),
        });

        let (_client, stream) = runtime.block_on(async {
            let client = RpcClient::new(outbound.clone(), replies);
            for id in 0..255u64 {
                outbound
                    .try_send(
                        serde_json::to_string(&ClientFrame {
                            id,
                            method: Some("Nope".into()),
                            params: serde_json::Value::Null,
                            cancel: false,
                        })
                        .unwrap(),
                    )
                    .unwrap();
            }
            // The request takes the last slot: the queue is now full.
            let stream = client
                .subscribe(
                    methods::WATCH_CHECKOUT_CHANGE_REQUEST,
                    serde_json::Value::Null,
                )
                .await
                .unwrap();
            assert!(matches!(
                outbound.try_send("overflow".into()),
                Err(tokio::sync::mpsc::error::TrySendError::Full(_))
            ));
            (client, stream)
        });

        // Released off the runtime, on a thread with no ambient handle.
        std::thread::spawn(move || drop(stream)).join().unwrap();

        // The server comes up and drains the queue.
        runtime.block_on(async {
            tokio::spawn(serve_connection(service, server_out, wire));
            tokio::time::timeout(std::time::Duration::from_secs(5), dropped_rx)
                .await
                .expect("the server received the cancel")
                .expect("drop signal");
        });
    }

    #[tokio::test]
    async fn dropping_stream_receiver_cancels_server_side() {
        let client = memory_client(Arc::new(TestService));
        let items = client
            .subscribe("Never", serde_json::Value::Null)
            .await
            .unwrap();
        drop(items);
        // The next unary call still works — the dead stream didn't wedge the connection.
        let echoed = client.call("Echo", serde_json::json!(2)).await.unwrap();
        assert_eq!(echoed, serde_json::json!(2));
    }
}
