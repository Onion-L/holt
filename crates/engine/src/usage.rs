//! The per-chat usage ledger (usage-ledger spec, tickets 01–02): one
//! append-only JSONL file per chat under `usage/<chatId>.jsonl`, one record
//! per metered provider round-trip — all token fields, the attribution
//! source (`kind`: Turn work, Subagent, Compaction, Auto-review, or Title
//! task), provider, model, the Turn's message id and outcome on Turn
//! records, and the upstream cost stored verbatim (Holt computes no
//! prices). The file follows the History record's durability shapes: a
//! version header line, the append atomicity pattern (header on an empty
//! file, a repaired missing final newline), and a tolerant reader that
//! skips a crash-truncated trailing line. A damaged file is quarantined
//! `.corrupt` (kept, never overwritten) and totals restart from zero —
//! bookkeeping never blocks the chat.
//!
//! Write choreography: records captured inside a Turn — the loop's own
//! round-trips (assistant message plus its tool results' usage as one
//! record), its automatic Compactions, and its auto-review passes —
//! accumulate on the chat's runtime and land as ONE batch append at
//! settlement, after queue completion. Calls outside the Turn model — the
//! Title task and manual Compaction — append immediately at completion.
//! Subagent round-trips (their internal Compaction and auto-review calls
//! included, all one `subagent` kind) are booked from the delegation's
//! billing vector into the PARENT chat's batch, stamped with the child
//! doc id; no child ledger file ever exists. Every write is
//! fire-and-forget — a failed append is logged and costs only the record,
//! never the Turn, the queue, or the terminal event. A crash before
//! settlement loses the running Turn's batch, unrepaired, by design.
//!
//! A round-trip is booked when the provider REPORTED: an aborted or errored
//! response carries its usage and books like a clean one, so an interrupted
//! call keeps whatever arrived. A request nobody ever answered (cancelled
//! mid-flight, a transport that died silently) has no report and books
//! nothing — waiting for one is exactly what the cancellation race exists
//! to avoid. A failure BEFORE the provider reported anything (a 429, an auth
//! rejection, a refused connection) is the one shape that books zeros
//! without moving the occupancy numerator: it never reached a usage event,
//! so its empty report is no report at all.
//!
//! Deleting a chat archives before it deletes: the chat's whole ledger
//! segment is appended — chat-attributed — to the device-level
//! `usage/archive.jsonl` (grow-only, the Usage overview's feed),
//! then the per-chat file and its `.corrupt` siblings are removed. Chat-level
//! data dies with the chat; the device stream survives it. Archiving is
//! best-effort — a failure logs and the delete proceeds.
//!
//! Orchestration tasks bill through the same ledger (dynamic-orchestration
//! §3.7: 以根聊天归账，按任务标记来源，列表按引用汇总): a task turn's
//! round-trips — its in-Turn compactions included — land stamped with the
//! task and run ids in the ROOT chat's ledger, appended immediately at the
//! turn's settle ([`book_task_usage`]; a task turn is not the root's Turn,
//! so no settlement would ever flush a pending batch on its behalf). There
//! is no per-task ledger file. Every capture mints a per-call `requestId`,
//! and the replay keeps the FIRST record per id: a re-booking of calls
//! already on disk — one that raced a restart between this append and the
//! task record's settle commit, or one a future recovery slice replays —
//! bills them once, while two real calls always carry distinct ids and both
//! count. Records from before the ids existed (every ledger written before
//! task attribution) load unchanged and never dedup.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use holt_core::agent::types::StreamFn;
use holt_core::ai::types::{
    AssistantMessage, Context, Message, Model, Tool, ToolResultMessage, Usage, UsageCost,
    UserContent,
};
use holt_core::ai::utils::deferred_tools::{
    DeferredToolSplit, model_defers_tool_schemas, split_deferred_tools,
};

use crate::agent::ChatRuntime;
use crate::store::id_is_path_safe;

/// The ledger format version carried by the header line.
const USAGE_VERSION: u32 = 1;

/// What caused a model call (the record's attribution source). A later kind
/// — the goal verifier — joins here with its own variant.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum UsageKind {
    Turn,
    Subagent,
    Compaction,
    AutoReview,
    Title,
    GoalCheck,
    BusyReply,
    Review,
}

impl UsageKind {
    /// The wire key this kind rides in the frame's `byKind` breakdown.
    /// Pinned by test against the serde form a record's `kind` writes, so
    /// the ledger line and the frame never disagree about a source's
    /// spelling.
    pub(crate) fn kind_key(self) -> &'static str {
        match self {
            Self::Turn => "turn",
            Self::Subagent => "subagent",
            Self::Compaction => "compaction",
            Self::AutoReview => "auto-review",
            Self::Title => "title",
            Self::GoalCheck => "goal-check",
            Self::BusyReply => "busy-reply",
            Self::Review => "review",
        }
    }
}

/// The terminal outcome a Turn stamps onto its records; `None` on records
/// from calls outside the Turn model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum TurnOutcome {
    Succeeded,
    Failed,
    Interrupted,
}

impl TurnOutcome {
    /// The ledger's stamp for a run's terminal `TurnEnd` (ADR-turn-completion-is-an-engine-owned-event) — the
    /// failure reason stays on the terminal event; the record keeps only
    /// the outcome.
    pub(crate) fn of(end: &crate::agent::TurnEnd) -> Self {
        match end {
            crate::agent::TurnEnd::Succeeded => Self::Succeeded,
            crate::agent::TurnEnd::Failed { .. } => Self::Failed,
            crate::agent::TurnEnd::Interrupted => Self::Interrupted,
        }
    }
}

/// One metered provider round-trip. Token fields mirror the upstream
/// `Usage`; `cost` rides verbatim; `messageId`/`turnOutcome` are stamped at
/// Turn settlement; `subagentDocId` marks a subagent's record in its parent
/// chat's ledger; `taskId`/`runId` stamp a task-caused call in its root
/// chat's ledger; `requestId` is the per-call identity the dedup keys on;
/// `chatId` is set only on archive lines, where the filename no longer
/// carries the attribution. The three id fields default on read so every
/// ledger written before they existed replays unchanged.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UsageRecord {
    pub kind: UsageKind,
    pub provider: String,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_outcome: Option<TurnOutcome>,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write_1h: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<u64>,
    pub cost: UsageCost,
    pub timestamp: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subagent_doc_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chat_id: Option<String>,
}

impl UsageRecord {
    /// One round-trip from a completed assistant message — the raw report,
    /// read before any caller decides what persists, so failed and aborted
    /// answers stay billed. Turn records get their message id and outcome
    /// at settlement; subagent records carry the child doc id from their
    /// caller; task records get their task and run stamps at the root
    /// ledger's booking entry. The request id minted here is the call's
    /// dedup identity — one per real round-trip, stable across every
    /// re-serialization of the record.
    pub(crate) fn from_message(kind: UsageKind, message: &AssistantMessage) -> Self {
        let timestamp = if message.timestamp > 0 {
            message.timestamp
        } else {
            chrono::Utc::now().timestamp_millis()
        };
        Self {
            kind,
            provider: message.provider.clone(),
            model: message.model.clone(),
            message_id: None,
            turn_outcome: None,
            input: message.usage.input,
            output: message.usage.output,
            cache_read: message.usage.cache_read,
            cache_write: message.usage.cache_write,
            cache_write_1h: message.usage.cache_write_1h,
            reasoning: message.usage.reasoning,
            cost: message.usage.cost,
            timestamp,
            subagent_doc_id: None,
            task_id: None,
            run_id: None,
            request_id: Some(uuid::Uuid::new_v4().to_string()),
            chat_id: None,
        }
    }

    /// The record's gross token count — the four headline fields, the number
    /// a chat's total and a spawn chip's summary both show.
    pub(crate) fn gross(&self) -> u64 {
        self.input + self.output + self.cache_read + self.cache_write
    }

    /// Fold a second usage report into this record — the round-trip's tool
    /// results, when a provider bills them separately from the assistant
    /// message.
    fn add_usage(&mut self, usage: &Usage) {
        self.input += usage.input;
        self.output += usage.output;
        self.cache_read += usage.cache_read;
        self.cache_write += usage.cache_write;
        if let Some(n) = usage.cache_write_1h {
            *self.cache_write_1h.get_or_insert(0) += n;
        }
        if let Some(n) = usage.reasoning {
            *self.reasoning.get_or_insert(0) += n;
        }
        self.cost.input.0 += usage.cost.input.0;
        self.cost.output.0 += usage.cost.output.0;
        self.cost.cache_read.0 += usage.cost.cache_read.0;
        self.cost.cache_write.0 += usage.cost.cache_write.0;
        self.cost.total.0 += usage.cost.total.0;
    }
}

/// The token fields a record carries, summed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TokenSum {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub cache_write_1h: Option<u64>,
    pub reasoning: Option<u64>,
}

/// A chat's replayed running totals: per-kind sums (consumers filter by
/// source themselves) plus the headline gross token count — input, output,
/// and both cache fields, the number the status line will show.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct UsageTotals {
    pub by_kind: BTreeMap<UsageKind, TokenSum>,
    pub gross: u64,
    /// How many records these totals were summed from — the frame's record
    /// count, so building a frame never has to re-read the ledger file.
    pub records: u64,
}

impl UsageTotals {
    pub(crate) fn add_record(&mut self, record: &UsageRecord) {
        let sum = self.by_kind.entry(record.kind).or_default();
        sum.input += record.input;
        sum.output += record.output;
        sum.cache_read += record.cache_read;
        sum.cache_write += record.cache_write;
        if let Some(n) = record.cache_write_1h {
            *sum.cache_write_1h.get_or_insert(0) += n;
        }
        if let Some(n) = record.reasoning {
            *sum.reasoning.get_or_insert(0) += n;
        }
        self.records += 1;
        self.gross += record.gross();
    }
}

/// The gross token count of an upstream report — input, output, and both
/// cache fields. Holt's one definition of "total tokens": the ledger, the
/// usage frame, and a spawn chip's summary all read it.
pub(crate) fn gross_tokens(usage: &Usage) -> u64 {
    usage.input + usage.output + usage.cache_read + usage.cache_write
}

/// The chat's live Context report: the shared immutable snapshot plus its
/// serialized JSON, written together under one lock so a frame's spliced
/// `context` always matches the snapshot the engine would hand out.
pub(crate) struct ContextSlot {
    pub(crate) snapshot: Arc<holt_proto::ChatContextSnapshot>,
    pub(crate) json: Arc<serde_json::Value>,
}

/// Capture the exact converted Context the main loop is about to send. This
/// wrapper is mounted only on the main agent loop — not on compaction, title,
/// gate-review, or subagent transports — so auxiliary model calls cannot
/// replace the chat's report.
///
/// The capture costs a full prompt/message/tool copy, so it is skipped while
/// nobody holds a `WatchChatUsage` stream: the report is an inspection
/// surface someone opened, and an unwatched chat's later open builds a
/// `PreviewChatContext` on demand. Any snapshot left over from a watched
/// moment is retired here too — the request this capture belongs to just
/// superseded it, and the next subscription's frame must say so rather
/// than keep showing it.
pub(crate) fn capture_context(chat: &ChatRuntime, model: &Model, context: &Context, cwd: &str) {
    if chat.usage_tx.receiver_count() == 0 {
        clear_snapshot(chat);
        return;
    }
    let snapshot = context_snapshot(model, context, cwd);
    store_snapshot(chat, snapshot);
    publish(chat);
}

/// Install a freshly built snapshot as the chat's current context report,
/// caching its serialized form so a frame publish splices the same JSON
/// instead of deep-serializing the whole Context again.
fn store_snapshot(chat: &ChatRuntime, snapshot: holt_proto::ChatContextSnapshot) {
    let json = serde_json::to_value(&snapshot).expect("context snapshot serializes");
    *chat
        .context_snapshot
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(ContextSlot {
        snapshot: Arc::new(snapshot),
        json: Arc::new(json),
    });
}

/// Drop a preview snapshot so the next report open rebuilds it against
/// current state. A captured real request is kept — it stays the truth about
/// the last request even when the selection or a mode moves.
pub(crate) fn clear_context_preview(chat: &ChatRuntime) {
    let mut slot = chat
        .context_snapshot
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if !slot
        .as_ref()
        .is_some_and(|current| current.snapshot.preview)
    {
        return;
    }
    *slot = None;
    drop(slot);
    publish(chat);
}

/// Retire any snapshot without publishing. An unwatched request supersedes
/// both actual and preview captures; the next subscription reports the empty
/// slot so the report rebuilds on demand.
fn clear_snapshot(chat: &ChatRuntime) {
    *chat
        .context_snapshot
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = None;
}

/// Publish a next-request preview only while no real request has superseded
/// it. The slot lock covers the check and write, so a transport capture either
/// wins before this call or replaces the preview immediately afterwards.
pub(crate) fn publish_context_preview(
    chat: &ChatRuntime,
    model: &Model,
    context: &Context,
    cwd: &str,
    loading_mcp_servers: Vec<String>,
) -> Arc<holt_proto::ChatContextSnapshot> {
    let mut snapshot = context_snapshot(model, context, cwd);
    snapshot.preview = true;
    snapshot.loading_mcp_servers = loading_mcp_servers;
    let mut slot = chat
        .context_snapshot
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if slot
        .as_ref()
        .is_some_and(|current| !current.snapshot.preview)
    {
        return slot.as_ref().expect("checked").snapshot.clone();
    }
    let json = serde_json::to_value(&snapshot).expect("context snapshot serializes");
    *slot = Some(ContextSlot {
        snapshot: Arc::new(snapshot.clone()),
        json: Arc::new(json),
    });
    let snapshot = slot.as_ref().expect("just stored").snapshot.clone();
    drop(slot);
    publish(chat);
    snapshot
}

fn context_snapshot(
    model: &Model,
    context: &Context,
    cwd: &str,
) -> holt_proto::ChatContextSnapshot {
    use holt_proto::{ChatContextEntry as Entry, ChatContextEntryKind as Kind};

    // An MCP tool's loading state is derived from the captured Context, never
    // tracked beside it. The provider's own split says which tools it keeps
    // out of the static tool list. The bootstrap pair's `deferred_tool_names`
    // names every mounted tool without delivering its schema. Only a real
    // loader result's `added_tool_names` marks a definition as handed over.
    //
    // A deferred tool counts and shows only its catalog line, which the
    // bootstrap result row carries in full; that row gives the deferred
    // rows' share back below so the catalog is counted once. A loaded tool
    // counts its full schema — and on a provider that does not defer
    // schemas, every tool is loaded.
    let split = split_deferred_tools(context, model_defers_tool_schemas(model), |name| {
        name.to_string()
    });
    let loaded = loader_loaded_names(context);

    let mut entries = Vec::new();
    // The prompt-side rows broken out of the System prompt: rules files and
    // advertised skills. They are built before the System prompt row because
    // that row reports only the tokens left after their share.
    let prompt_children = context
        .system_prompt
        .as_deref()
        .map(prompt_children_entries)
        .unwrap_or_default();
    if let Some(prompt) = &context.system_prompt {
        entries.push(system_prompt_entry(prompt, &prompt_children));
    }
    // Grouping changes only the report's presentation. Neither the provider
    // tools nor the System Prompt string is rewritten here.
    let mut builtins = Vec::new();
    let mut servers: Vec<(String, Vec<Tool>)> = Vec::new();
    for tool in context.tools.as_deref().unwrap_or_default() {
        if let Some(server) = mcp_server_name(&tool.name) {
            if let Some((_, tools)) = servers.iter_mut().find(|(name, _)| name == server) {
                tools.push(tool.clone());
            } else {
                servers.push((server.to_string(), vec![tool.clone()]));
            }
        } else {
            builtins.push(tool.clone());
        }
    }
    if !builtins.is_empty() {
        let children = tool_entries("tool", &builtins, |_| None);
        entries.push(Entry {
            id: "tools".into(),
            kind: Kind::ToolDefinitions,
            name: None,
            content: String::new(),
            estimated_tokens: children.iter().map(|tool| tool.estimated_tokens).sum(),
            children,
            tool_loading_state: None,
        });
    }
    for (index, (server, tools)) in servers.into_iter().enumerate() {
        let children = tool_entries(&format!("mcp-{index}-tool"), &tools, |tool| {
            Some(loading_state(&tool.name, &split, &loaded))
        });
        entries.push(Entry {
            id: format!("mcp-{index}"),
            kind: Kind::McpServer,
            name: Some(server),
            content: String::new(),
            estimated_tokens: children.iter().map(|tool| tool.estimated_tokens).sum(),
            children,
            tool_loading_state: None,
        });
    }
    entries.extend(prompt_children);
    // The bootstrap result row carries the whole catalog text, and the
    // deferred tool rows now count their own catalog lines. Subtract that
    // share from the row so the catalog is counted once — the same shape as
    // the System prompt row giving up its rules and skills children.
    let deferred_catalog_tokens: u64 = entries
        .iter()
        .filter(|entry| entry.kind == Kind::McpServer)
        .flat_map(|entry| entry.children.iter())
        .filter(|tool| tool.tool_loading_state == Some(holt_proto::ToolLoadingState::Deferred))
        .map(|tool| tool.estimated_tokens)
        .sum();
    entries.extend(context.messages.iter().enumerate().map(|(index, message)| {
        let (kind, name) = match message {
            Message::User(_) => (Kind::UserMessage, None),
            Message::Assistant(_) => (Kind::AssistantMessage, None),
            Message::ToolResult(result) => (Kind::ToolResult, Some(result.tool_name.clone())),
        };
        let mut estimated_tokens = holt_core::ai::utils::estimate::estimate_message_tokens(message);
        if let Message::ToolResult(result) = message
            && result.tool_call_id == crate::mcp::BOOTSTRAP_CALL_ID
        {
            estimated_tokens = estimated_tokens.saturating_sub(deferred_catalog_tokens);
        }
        Entry {
            id: format!("message-{index}"),
            kind,
            name,
            estimated_tokens,
            content: message_content(message),
            children: Vec::new(),
            tool_loading_state: None,
        }
    }));
    holt_proto::ChatContextSnapshot {
        model: model.id.clone(),
        cwd: Some(cwd.to_string()),
        preview: false,
        entries,
        loading_mcp_servers: Vec::new(),
    }
}

fn mcp_server_name(tool_name: &str) -> Option<&str> {
    tool_name
        .strip_prefix("mcp__")
        .and_then(|name| name.split_once("__").map(|(server, _)| server))
}

/// The names a real `mcp_tools` call handed to the model. The bootstrap pair
/// carries only `deferred_tool_names`, not `added_tool_names`; a failed load
/// handed nothing over.
fn loader_loaded_names(context: &Context) -> BTreeSet<String> {
    let mut loaded = BTreeSet::new();
    for message in &context.messages {
        if let Message::ToolResult(result) = message
            && result.tool_name == crate::mcp::LOADER_TOOL_NAME
            && result.tool_call_id != crate::mcp::BOOTSTRAP_CALL_ID
            && !result.is_error
        {
            loaded.extend(result.added_tool_names.iter().flatten().cloned());
        }
    }
    loaded
}

/// One MCP tool's state: deferred only when the provider keeps it out of the
/// static tool list and no real load has delivered it. An empty immediate
/// list means the provider moved every marked tool back into the static list
/// (Anthropic's all-marked fallback), so nothing is deferred.
fn loading_state(
    name: &str,
    split: &DeferredToolSplit,
    loaded: &BTreeSet<String>,
) -> holt_proto::ToolLoadingState {
    if !split.immediate.is_empty() && split.deferred.contains_key(name) && !loaded.contains(name) {
        holt_proto::ToolLoadingState::Deferred
    } else {
        holt_proto::ToolLoadingState::Loaded
    }
}

fn tool_entries(
    prefix: &str,
    tools: &[Tool],
    state: impl Fn(&Tool) -> Option<holt_proto::ToolLoadingState>,
) -> Vec<holt_proto::ChatContextEntry> {
    use holt_proto::ToolLoadingState;

    tools
        .iter()
        .enumerate()
        .map(|(index, tool)| {
            let state = state(tool);
            // A deferred tool's request carries only its catalog line, so the
            // row counts and shows exactly that line; every other tool sends
            // its full definition.
            let (estimated_tokens, content) = match state {
                Some(ToolLoadingState::Deferred) => {
                    let line = crate::mcp::catalog_line(&tool.name, &tool.description);
                    (
                        holt_core::ai::utils::estimate::estimate_text_tokens(&line),
                        line,
                    )
                }
                _ => (
                    holt_core::ai::utils::estimate::estimate_text_tokens(
                        &serde_json::to_string(tool).unwrap_or_default(),
                    ),
                    serde_json::to_string_pretty(tool)
                        .unwrap_or_else(|_| "[unserializable tool]".into()),
                ),
            };
            holt_proto::ChatContextEntry {
                id: format!("{prefix}-{index}"),
                kind: holt_proto::ChatContextEntryKind::Tool,
                name: Some(tool.name.clone()),
                estimated_tokens,
                content,
                children: Vec::new(),
                tool_loading_state: state,
            }
        })
        .collect()
}

/// Keep advertised skills behind one collapsible top-level group while
/// preserving each child's exact source block in the System Prompt row.
/// This is a structural reader of the upstream formatter, not an XML rewrite.
fn skill_entries(prompt: &str) -> Vec<holt_proto::ChatContextEntry> {
    let Some((_, rest)) = prompt.rsplit_once("<available_skills>") else {
        return Vec::new();
    };
    let block = rest.split("</available_skills>").next().unwrap_or(rest);
    let mut remaining = block;
    let mut entries = Vec::new();
    while let Some(start) = remaining.find("<skill>") {
        let skill = &remaining[start..];
        let Some(end) = skill.find("</skill>") else {
            break;
        };
        let end = end + "</skill>".len();
        let content = skill[..end].trim().to_string();
        let name = content
            .split("<name>")
            .nth(1)
            .and_then(|rest| rest.split("</name>").next())
            .map(str::trim)
            .map(|name| {
                name.replace("&lt;", "<")
                    .replace("&gt;", ">")
                    .replace("&quot;", "\"")
                    .replace("&apos;", "'")
                    .replace("&amp;", "&")
            });
        entries.push(holt_proto::ChatContextEntry {
            id: format!("skill-{}", entries.len()),
            kind: holt_proto::ChatContextEntryKind::Skill,
            name,
            estimated_tokens: holt_core::ai::utils::estimate::estimate_text_tokens(&content),
            content,
            children: Vec::new(),
            tool_loading_state: None,
        });
        remaining = &skill[end..];
    }
    if entries.is_empty() {
        return entries;
    }
    let estimated_tokens = entries.iter().map(|skill| skill.estimated_tokens).sum();
    vec![holt_proto::ChatContextEntry {
        id: "skills".into(),
        kind: holt_proto::ChatContextEntryKind::Skills,
        name: None,
        content: String::new(),
        estimated_tokens,
        children: entries,
        tool_loading_state: None,
    }]
}

/// The prompt-side rows the System prompt row is split into: each AGENTS.md
/// file on the walk and the advertised skills group. Their tokens are a
/// subset of the prompt's, so [`system_prompt_entry`] subtracts them.
fn prompt_children_entries(prompt: &str) -> Vec<holt_proto::ChatContextEntry> {
    let mut entries = project_instructions_entries(prompt);
    entries.extend(skill_entries(prompt));
    entries
}

/// The System prompt row: the full text the request sends, with only the
/// tokens no child row accounts for. The Context report's categories must
/// partition the context, never count the rules and skills twice.
fn system_prompt_entry(
    prompt: &str,
    children: &[holt_proto::ChatContextEntry],
) -> holt_proto::ChatContextEntry {
    let child_tokens: u64 = children.iter().map(|entry| entry.estimated_tokens).sum();
    holt_proto::ChatContextEntry {
        id: "system".into(),
        kind: holt_proto::ChatContextEntryKind::SystemPrompt,
        name: None,
        estimated_tokens: holt_core::ai::utils::estimate::estimate_text_tokens(prompt)
            .saturating_sub(child_tokens),
        content: prompt.to_string(),
        children: Vec::new(),
        tool_loading_state: None,
    }
}

/// Extract ProjectInstructions entries from the system prompt by looking for
/// `Project instructions from <path>:` markers. Each extracted instruction is
/// returned as a separate entry with ProjectInstructions kind. Trailing skills
/// and mode sections are not part of the last file's block.
fn project_instructions_entries(prompt: &str) -> Vec<holt_proto::ChatContextEntry> {
    use holt_proto::{ChatContextEntry as Entry, ChatContextEntryKind as Kind};

    const MARKER: &str = "\n\nProject instructions from ";
    const TRAILING_SECTION_MARKERS: [&str; 3] = [
        "\n\nThe following skills provide specialized instructions",
        "\n\n<available_skills>",
        "\n## Plan Mode (active)",
    ];

    let instructions_end = TRAILING_SECTION_MARKERS
        .iter()
        .filter_map(|marker| prompt.find(marker))
        .min()
        .unwrap_or(prompt.len());
    let region = &prompt[..instructions_end];

    let mut entries = Vec::new();
    let mut search_from = 0;
    while let Some(offset) = region[search_from..].find(MARKER) {
        let start = search_from + offset;
        let after_marker = &region[start + MARKER.len()..];
        let Some(colon) = after_marker.find(":\n") else {
            break;
        };
        let path = after_marker[..colon].trim();
        let content_start = start + MARKER.len() + colon + 2; // +2 for ":\n"
        let content_end = region[content_start..]
            .find(MARKER)
            .map(|pos| content_start + pos)
            .unwrap_or(region.len());

        entries.push(Entry {
            id: format!("project-instructions-{}", entries.len()),
            kind: Kind::ProjectInstructions,
            name: Some(path.to_string()),
            estimated_tokens: holt_core::ai::utils::estimate::estimate_text_tokens(
                &region[start..content_end],
            ),
            content: region[content_start..content_end].trim_end().to_string(),
            children: Vec::new(),
            tool_loading_state: None,
        });

        search_from = content_end;
    }

    entries
}

/// Only model-facing fields belong here: provider bookkeeping on
/// `AssistantMessage` and tool `details` are not context. Plain user text
/// stays readable; structured content retains every block, including images
/// and provider signatures, as pretty JSON.
fn message_content(message: &Message) -> String {
    if let Message::User(user) = message
        && let UserContent::Text(text) = &user.content
    {
        return text.clone();
    }
    let value = match message {
        Message::User(user) => serde_json::json!({
            "role": "user",
            "content": user.content,
        }),
        Message::Assistant(message) => serde_json::json!({
            "role": "assistant",
            "content": message.content,
        }),
        Message::ToolResult(result) => serde_json::json!({
            "role": "toolResult",
            "toolCallId": result.tool_call_id,
            "toolName": result.tool_name,
            "content": result.content,
            "isError": result.is_error,
        }),
    };
    serde_json::to_string_pretty(&value).unwrap_or_else(|_| "[unserializable message]".into())
}

/// The latest main-run provider report: the number the occupancy numerator
/// divides. Its request input plus both cache fields — what the provider had
/// to read and write to answer — and nothing else: a subagent's round-trips
/// never move it, because a child does not fill its parent's History.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LastReport {
    input: u64,
    cache_read: u64,
    cache_write: u64,
}

impl LastReport {
    fn of(usage: &Usage) -> Self {
        Self {
            input: usage.input,
            cache_read: usage.cache_read,
            cache_write: usage.cache_write,
        }
    }

    fn tokens(&self) -> u64 {
        self.input + self.cache_read + self.cache_write
    }

    /// Whether the provider reported nothing at all. A request that failed
    /// before its stream opened (`429`, a rejected key, a refused
    /// connection) carries an all-zero usage — that is the absence of a
    /// report, not a context of zero tokens.
    fn is_empty(&self) -> bool {
        self.tokens() == 0
    }
}

/// The occupancy denominator's inputs. `by_model` is the engine's catalog —
/// every model it can run, keyed by wire id — where a bare custom id maps
/// to `None` by contract: its window is a cloned template's guess, and an
/// unknown window must read as unknown rather than as a number (a live
/// model record carries its own window). `selected`
/// is the chat's own selection, which answers while its queue holds nothing
/// next.
#[derive(Clone, Debug, Default)]
pub(crate) struct OccupancyWindows {
    by_model: BTreeMap<String, Option<u64>>,
    selected: Option<String>,
}

impl OccupancyWindows {
    /// The window of the model the chat runs NEXT: the queue's item when it
    /// has one, else the chat's selection. `None` is "unknown window" — a
    /// bare custom id, or a model no catalog row covers — and the UI shows
    /// absolute tokens instead of a percentage.
    fn window_for(&self, queue_model: Option<&str>) -> Option<u64> {
        let wire = queue_model.or(self.selected.as_deref())?;
        self.by_model.get(wire).copied().flatten()
    }
}

/// The wire id the occupancy windows are keyed by. Both a provider-qualified
/// `provider/model` (what the composer sends) and a bare `model` (what a
/// stored chat config may hold) arrive here, so the provider half is
/// normalized in.
pub(crate) fn wire_model_id(provider: &str, model: &str) -> String {
    format!("{provider}/{}", model.rsplit('/').next().unwrap_or(model))
}

/// Seed the chat's occupancy tables: the engine's whole catalog plus the
/// chat's current selection. Called where a usage watch opens — the one
/// moment the engine holds both the catalog and the chat.
pub(crate) fn seed_occupancy(
    chat: &ChatRuntime,
    windows: BTreeMap<String, Option<u64>>,
    selected: Option<String>,
) {
    *chat.usage_windows.lock().unwrap_or_else(|e| e.into_inner()) = OccupancyWindows {
        by_model: windows,
        selected,
    };
}

/// Move the chat's selection — the denominator's answer while the queue
/// holds nothing next. The catalog half refreshes when a usage watch
/// (re)opens: a builtin window never moves within a process, a bare custom
/// id is unknown whether or not its settings entry is still there, and a
/// live record's window is whatever the seed captured.
pub(crate) fn set_selected_model(chat: &ChatRuntime, selected: Option<String>) {
    let changed = {
        let mut windows = chat.usage_windows.lock().unwrap_or_else(|e| e.into_inner());
        let changed = windows.selected != selected;
        windows.selected = selected;
        changed
    };
    if changed {
        // The denominator moved, so the frame moves with it: with nothing in
        // the queue next, the selection's window IS the occupancy divisor.
        // A preview built for the previous selection is stale the same way —
        // the next report open rebuilds it against the new target.
        clear_context_preview(chat);
        publish(chat);
    }
}

/// The chat's usage frame: the ledger's running totals over settled batches
/// AND the running Turn's buffered records (so the number is live before it
/// settles), plus the occupancy of the request the chat would run next —
/// derived for display only, never persisted.
///
/// The occupancy numerator is the latest main-run report
/// ([`LastReport`]); until this process has seen one the frame falls back to
/// the History-based estimate and says so (`estimated`), which is also what
/// a restart resumes from. The denominator is the window of the model the
/// chat's queue runs next, the chat's own selection while the queue holds
/// nothing, and absent when that window is unknown (a custom model) — the
/// UI then shows absolute tokens instead of a percentage.
///
/// The frame itself carries no Context: [`publish`] splices the chat's
/// cached snapshot JSON in, so a booking between two requests does not
/// re-serialize the whole prompt and message list.
pub(crate) fn watch_snapshot(chat: &ChatRuntime) -> holt_proto::ChatUsage {
    let mut totals = chat
        .usage_totals
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    {
        let pending = chat.usage_pending.lock().unwrap_or_else(|e| e.into_inner());
        for record in pending.iter() {
            totals.add_record(record);
        }
    }
    let context_window = {
        // The queue's own answer, so the denominator follows the item that
        // will actually run — the executing one first, then the head.
        let next_model = {
            let queue = chat.queue.lock().unwrap_or_else(|e| e.into_inner());
            queue
                .next_request()
                .map(|request| wire_model_id(&request.provider.0, &request.model))
        };
        chat.usage_windows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .window_for(next_model.as_deref())
    };
    let report = *chat
        .usage_last_report
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let estimated = report.is_none();
    let tokens = report.map_or_else(
        || {
            holt_core::agent::harness::compaction::compaction::estimate_context_tokens(
                &chat.history.read().unwrap_or_else(|e| e.into_inner()),
            )
            .tokens as u64
        },
        |report| report.tokens(),
    );
    let by_kind = totals
        .by_kind
        .iter()
        .map(|(kind, sum)| {
            (
                kind.kind_key().to_string(),
                holt_proto::ChatUsageTokens {
                    input: sum.input,
                    output: sum.output,
                    cache_read: sum.cache_read,
                    cache_write: sum.cache_write,
                },
            )
        })
        .collect();
    holt_proto::ChatUsage {
        gross: totals.gross,
        by_kind,
        record_count: totals.records,
        occupancy: holt_proto::ChatOccupancy {
            tokens,
            context_window,
            estimated,
        },
        context: None,
    }
}

/// Publish the chat's frame. Every booking publishes once, and the watch
/// keeps only the latest value for a lagging subscriber, so publishing from
/// several places is cheap and lossy by design.
///
/// The Context rides EVERY frame as the chat's cached snapshot JSON: one
/// deep serialization per snapshot, one JSON clone per booking. The clone
/// is the accepted trade — the watch is lossy (a subscriber that was not
/// polling sees only the newest value), so "carry the context only when it
/// changed" would let a capture's frame be superseded by the settlement's
/// and never seen at all; a delta protocol would need a lossless channel
/// first.
pub(crate) fn publish(chat: &ChatRuntime) {
    let context = chat
        .context_snapshot
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|slot| slot.json.clone());
    let mut frame = serde_json::to_value(watch_snapshot(chat)).expect("usage frame serializes");
    if let Some(context) = context
        && let Some(object) = frame.as_object_mut()
    {
        object.insert("context".into(), (*context).clone());
    }
    let _ = chat.usage_tx.send(frame);
}

/// Per-chat ledger file, guarded by the shared id path-safety rule. The id
/// `archive` is reserved for the device-wide stream — a chat so named keeps
/// no per-chat file rather than writing the archive as its own ledger.
pub(crate) fn usage_path(data_dir: &Path, chat_id: &str) -> Option<PathBuf> {
    if !id_is_path_safe(chat_id) || chat_id == "archive" {
        return None;
    }
    Some(data_dir.join("usage").join(format!("{chat_id}.jsonl")))
}

/// The device-level, grow-only stream deleted chats archive into.
fn archive_path(data_dir: &Path) -> PathBuf {
    data_dir.join("usage").join("archive.jsonl")
}

/// Append one batch of records — the whole settlement append — creating the
/// file (header first) when the chat has no ledger yet. One open per batch:
/// a Turn's records land as one contiguous segment.
pub(crate) fn append_records(
    data_dir: &Path,
    chat_id: &str,
    records: &[UsageRecord],
) -> std::io::Result<()> {
    let Some(path) = usage_path(data_dir, chat_id) else {
        return Ok(());
    };
    append_lines(&path, records)
}

/// The History record's append atomicity pattern, applied to any ledger
/// file: header on an empty file (never on a mere create, so a crash between
/// the two leaves no headerless file), a repaired missing final newline, and
/// one line per record.
fn append_lines(path: &Path, records: &[UsageRecord]) -> std::io::Result<()> {
    if records.is_empty() {
        return Ok(());
    }
    let dir = path
        .parent()
        .expect("ledger path has a parent")
        .to_path_buf();
    std::fs::create_dir_all(&dir)?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)?;
    if file.metadata()?.len() == 0 {
        let header = serde_json::json!({ "version": USAGE_VERSION });
        writeln!(file, "{header}")?;
    } else {
        // A crash may leave a partial record or only omit its newline. Keep
        // those bytes, but isolate them from every later append.
        file.seek(SeekFrom::End(-1))?;
        let mut last = [0];
        file.read_exact(&mut last)?;
        if last[0] != b'\n' {
            file.write_all(b"\n")?;
        }
    }
    for record in records {
        let line = serde_json::to_string(record)
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        writeln!(file, "{line}")?;
    }
    Ok(())
}

/// Replay a chat's ledger. A missing or empty file is no ledger; an
/// unreadable header or an unknown version is an error the caller decides
/// how to surface (the runtime quarantines); a truncated or undecodable
/// trailing line — the crash-mid-append shape — is treated as absent. A
/// record whose `requestId` a previous record already carried is the
/// re-booking of a call that is on disk once (the first copy stands), so
/// it is skipped: the replay is per real model call, never per line.
/// Records without a request id — every ledger written before task
/// attribution — replay exactly as written.
pub(crate) fn load_records(data_dir: &Path, chat_id: &str) -> Result<Vec<UsageRecord>, String> {
    let Some(path) = usage_path(data_dir, chat_id) else {
        return Ok(Vec::new());
    };
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Vec::new());
        }
        Err(error) => return Err(format!("could not read {}: {error}", path.display())),
    };
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut lines = text.lines();
    let header = lines
        .next()
        .ok_or_else(|| format!("{}: usage ledger has no header line", path.display()))?;
    let version = serde_json::from_str::<serde_json::Value>(header)
        .ok()
        .and_then(|value| value.get("version").and_then(|v| v.as_u64()))
        .ok_or_else(|| format!("{}: unreadable usage ledger header", path.display()))?;
    if version != USAGE_VERSION as u64 {
        return Err(format!(
            "{}: unknown usage ledger format version {version} (supported: {USAGE_VERSION})",
            path.display()
        ));
    }
    let mut records = Vec::new();
    let mut seen_calls = BTreeSet::new();
    for line in lines {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<UsageRecord>(line) {
            Ok(record) => {
                if let Some(request_id) = &record.request_id
                    && !seen_calls.insert(request_id.clone())
                {
                    tracing::warn!(
                        target: "holt::usage",
                        chat_id,
                        %request_id,
                        "skipping a re-booked usage record already on disk"
                    );
                    continue;
                }
                records.push(record)
            }
            Err(error) => {
                tracing::warn!(target: "holt::usage", %error, "skipping undecodable usage ledger line")
            }
        }
    }
    Ok(records)
}

/// The chat ids with a live ledger file on disk — the archive's reserved
/// name and every quarantine sibling excluded. Attribution is the file
/// name: a live chat's records carry no chat id of their own.
pub(crate) fn ledger_chat_ids(data_dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(data_dir.join("usage")) else {
        return Vec::new();
    };
    let mut ids: Vec<String> = entries
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".jsonl") && id_is_path_safe(name.trim_end_matches(".jsonl")))
        .map(|name| name.trim_end_matches(".jsonl").to_string())
        // The reserved name never resolves through `usage_path`, so a
        // stray file so named is not a chat's ledger either.
        .filter(|id| id != "archive")
        .collect();
    ids.sort();
    ids
}

/// The device-level archive's readable records, best-effort: the version
/// header and any undecodable line are skipped, never fatal — the
/// aggregate counts what survives. A damaged archive is never quarantined
/// from here: stats are strictly read-only.
pub(crate) fn load_archive_records(data_dir: &Path) -> Vec<UsageRecord> {
    let bytes = match std::fs::read(archive_path(data_dir)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            tracing::warn!(target: "holt::usage", %error, "could not read the usage archive");
            return Vec::new();
        }
    };
    String::from_utf8_lossy(&bytes)
        .lines()
        .filter_map(|line| serde_json::from_str::<UsageRecord>(line).ok())
        .collect()
}

/// Warm the chat's in-memory totals from its ledger. A damaged file is set
/// aside — kept, never overwritten — and the totals continue from zero; the
/// chat works as though it had never been billed.
pub(crate) fn warm_totals(data_dir: &Path, chat_id: &str) -> UsageTotals {
    let mut totals = UsageTotals::default();
    match load_records(data_dir, chat_id) {
        Ok(records) => {
            for record in &records {
                totals.add_record(record);
            }
        }
        Err(reason) => {
            tracing::warn!(target: "holt::usage", %reason, "setting a damaged usage ledger aside");
            quarantine(data_dir, chat_id);
        }
    }
    totals
}

/// Rename a damaged ledger aside with a timestamped `.corrupt` suffix —
/// never over an earlier quarantine, so nothing is silently thrown away.
pub(crate) fn quarantine(data_dir: &Path, chat_id: &str) {
    let Some(path) = usage_path(data_dir, chat_id) else {
        return;
    };
    let stamp = chrono::Utc::now().timestamp_millis();
    let mut aside = path.with_extension(format!("jsonl.{stamp}.corrupt"));
    let mut bump = 1;
    while aside.exists() {
        aside = path.with_extension(format!("jsonl.{stamp}-{bump}.corrupt"));
        bump += 1;
    }
    if let Err(error) = std::fs::rename(&path, &aside)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(target: "holt::usage", %error, "could not set the damaged usage ledger aside");
    }
}

/// Buffer one round-trip of the running main-chat Turn, attributed to
/// `kind`, and publish the frame it moved. A child run's round-trips are not
/// booked here: the delegation's billing vector owns them
/// ([`capture_subagent_round_trip`]), so the child's buffer never becomes a
/// phantom child ledger.
fn book(chat: &ChatRuntime, kind: UsageKind, message: &AssistantMessage) {
    let record = UsageRecord::from_message(kind, message);
    chat.usage_pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(record);
    publish(chat);
}

/// Book one main-chat round-trip — the child-run guard the callers share.
fn capture(chat: &ChatRuntime, kind: UsageKind, message: &AssistantMessage) {
    if chat.child.is_some() {
        return;
    }
    book(chat, kind, message);
}

/// Buffer the Turn's own round-trip (the assistant response; a separately
/// billed tool result folds in via [`merge_tool_result`]) and take its
/// report as the occupancy numerator. The numerator is set before the frame
/// goes out, so the chat's first report flips the status line from the
/// History estimate to the measured number in the same frame. An empty
/// report leaves the previous numerator standing: a 429 says nothing about
/// how full the context is, and letting its zeros through would print
/// `0 / 272k · 0%` over a chat that still holds its History.
pub(crate) fn capture_round_trip(chat: &ChatRuntime, message: &AssistantMessage) {
    if chat.child.is_some() {
        return;
    }
    let report = LastReport::of(&message.usage);
    if !report.is_empty() {
        *chat
            .usage_last_report
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(report);
    }
    book(chat, UsageKind::Turn, message);
}

/// Fold a tool result's usage into the round-trip it belongs to — the MOST
/// RECENT buffered Turn record, not simply the last one: an auto-review pass
/// of the same round buffers its own record between the assistant message
/// and the tool result. The `Agent` delegation result is skipped: it carries
/// the child's TOTAL, already booked per-round-trip as `subagent` records.
pub(crate) fn merge_tool_result(chat: &ChatRuntime, result: &ToolResultMessage) {
    if chat.child.is_some() || result.tool_name == "Agent" {
        return;
    }
    let Some(usage) = &result.usage else {
        return;
    };
    {
        let mut pending = chat.usage_pending.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(turn) = pending
            .iter_mut()
            .rev()
            .find(|record| record.kind == UsageKind::Turn)
        {
            turn.add_usage(usage);
        }
    }
    publish(chat);
}

/// Buffer one auto-review pass of the running Turn. A child run's reviews
/// ride its delegation's billing vector instead (all `subagent` kind).
pub(crate) fn capture_review(chat: &ChatRuntime, response: &AssistantMessage) {
    capture(chat, UsageKind::AutoReview, response);
}

/// Buffer one automatic (in-Turn) Compaction summary response — it settles
/// with the Turn's batch. Child runs compact on the delegation's metered
/// transport and never book here.
pub(crate) fn capture_compaction(chat: &ChatRuntime, response: &AssistantMessage) {
    capture(chat, UsageKind::Compaction, response);
}

/// Buffer one subagent round-trip into the PARENT chat's batch — the
/// delegation's billing vector sees every request the child caused (its own
/// Compaction and auto-review calls included, one `subagent` kind), and the
/// child doc id is the only sub-task attribution.
pub(crate) fn capture_subagent_round_trip(
    parent: &ChatRuntime,
    child_doc_id: &str,
    message: &AssistantMessage,
) {
    let mut record = UsageRecord::from_message(UsageKind::Subagent, message);
    record.subagent_doc_id = Some(child_doc_id.to_string());
    parent
        .usage_pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(record);
    // The parent's frame moves with its ledger: a child's round-trip is the
    // parent chat's spend even while the child owns the run.
    publish(parent);
}

/// The History was just compacted: the last round-trip's report measured the
/// pre-compaction context, so drop it and let the occupancy fall back to the
/// compacted History's estimate until the next report.
pub(crate) fn forget_last_report(chat: &ChatRuntime) {
    *chat
        .usage_last_report
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = None;
    publish(chat);
}

/// Book a manual Compaction's summary response immediately — the queued
/// `/compact` runs outside the Turn model, so it never waits for a batch.
pub(crate) fn record_compaction(chat: &ChatRuntime, response: &AssistantMessage) {
    record_immediate(
        chat,
        UsageRecord::from_message(UsageKind::Compaction, response),
    );
}

/// Book the Title task's response immediately at completion — the task is
/// outside the Turn lifecycle (ADR-automatic-titles-run-outside-pi-hooks), and its chat attribution stands
/// even when the reply normalizes to no title at all.
pub(crate) fn record_title(chat: &ChatRuntime, response: &AssistantMessage) {
    record_immediate(chat, UsageRecord::from_message(UsageKind::Title, response));
}

/// Book one goal-verifier pass immediately (ADR-goal-mode-verified-loop-at-turn-settle): the check runs after
/// the Turn's batch settled, so the capture buffer would strand the record
/// until a next Turn that may never come.
pub(crate) fn record_goal_check(chat: &ChatRuntime, response: &AssistantMessage) {
    record_immediate(
        chat,
        UsageRecord::from_message(UsageKind::GoalCheck, response),
    );
}

/// Settle the finished Turn's usage: stamp the Turn's own records with its
/// message id and outcome (the Compaction and auto-review records in the
/// same batch keep their kind-only attribution), warm the totals, and land
/// the whole batch as ONE append — after queue completion,
/// fire-and-forget. A chat deleted mid-run drops its batch instead of
/// resurrecting a file (the removed check sits inside the persistence
/// lock, so a settle that waited out a concurrent delete still writes
/// nothing); a crash before this point loses it unrepaired.
pub(crate) fn settle_turn(chat: &ChatRuntime, message_id: &str, outcome: TurnOutcome) {
    let mut records =
        std::mem::take(&mut *chat.usage_pending.lock().unwrap_or_else(|e| e.into_inner()));
    if records.is_empty() {
        return;
    }
    for record in &mut records {
        if record.kind == UsageKind::Turn {
            record.message_id = Some(message_id.to_string());
            record.turn_outcome = Some(outcome);
        }
    }
    {
        // The removed check and the append stay inside the persistence lock,
        // so a settle that waited out a concurrent delete still writes
        // nothing.
        let _persistence = chat.persistence.lock().unwrap_or_else(|e| e.into_inner());
        if chat.chat_id.is_empty() || chat.is_removed() {
            return;
        }
        let mut totals = chat.usage_totals.lock().unwrap_or_else(|e| e.into_inner());
        for record in &records {
            totals.add_record(record);
        }
        drop(totals);
        if let Err(error) = append_records(&chat.data_dir, &chat.chat_id, &records) {
            tracing::warn!(target: "holt::usage", %error, "usage ledger append failed");
        }
    }
    // The frame is built outside the lock: it reads the ledger totals, the
    // queue, and (before the first report) the History, and no other
    // persistence user should wait behind that.
    publish(chat);
}

/// Book one record from a call outside the Turn model (the Title task and
/// manual Compaction paths above): appended immediately at completion,
/// never batched, still fire-and-forget. The removed check sits inside the
/// persistence lock for the same delete-race reason as [`settle_turn`].
fn record_immediate(chat: &ChatRuntime, record: UsageRecord) {
    {
        let _persistence = chat.persistence.lock().unwrap_or_else(|e| e.into_inner());
        if chat.chat_id.is_empty() || chat.is_removed() {
            return;
        }
        chat.usage_totals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .add_record(&record);
        if let Err(error) = append_records(&chat.data_dir, &chat.chat_id, &[record]) {
            tracing::warn!(target: "holt::usage", %error, "usage ledger append failed");
        }
    }
    publish(chat);
}

/// Book a task-caused call's records into the ROOT chat's ledger — the ONE
/// attribution entry every orchestration-task model call goes through
/// (dynamic-orchestration §3.7: 以根聊天归账，按任务、应答和审核标记来源，
/// 复用计量记录，列表按引用汇总). Task turns and their in-Turn compactions
/// book today, riding the driver's settle; approval, short-answer, and
/// review calls stamp their own kinds onto the same entry as their slices
/// land. Booking is immediate, never batched: a task turn is not the root's
/// Turn, so nothing would ever flush a pending batch on its behalf — and
/// the booking lands BEFORE the task record's settle commit (§3.2: 结算先
/// 持久化对话与证据，再提交…下一状态), so a restart in the window between
/// the two writes leaves the metered calls counted and only the record's
/// phase to recover.
///
/// Each record is stamped with the task and, when one ran, the run id. The
/// per-call request ids are the dedup unit: a record whose call the ledger
/// already holds is dropped here (this process's totals stay honest), and
/// the ledger replay drops its disk copy the same way ([`load_records`]) —
/// so a re-booking of the same calls, whatever path retries it, bills once
/// while two real calls always carry distinct ids and both count. A root
/// deleted mid-turn drops the batch: the delete won, and no ledger file may
/// resurrect behind it. Fire-and-forget like every booking — a failed
/// append costs the records, never the settle.
pub(crate) fn book_task_usage(
    runtime: &crate::agent::AgentRuntime,
    root_chat_id: &str,
    task_id: &str,
    run_id: Option<&str>,
    mut records: Vec<UsageRecord>,
) {
    if records.is_empty() {
        return;
    }
    for record in &mut records {
        record.task_id = Some(task_id.to_string());
        record.run_id = run_id.map(str::to_string);
    }
    // live_chat, never chat: the registry check sits inside the runtime
    // cache's lock, so a root deleted mid-turn resolves to nothing and the
    // cache never gains an entry the removal can never retire. The delete
    // won; the batch drops.
    let Some(root) = runtime.live_chat(root_chat_id) else {
        tracing::warn!(
            target: "holt::usage",
            task_id,
            root_chat_id,
            "dropping a task's usage records: the root chat is gone"
        );
        return;
    };
    {
        // The same lock every ledger append of this chat takes, so
        // concurrent task settles and the root's own Turn settles
        // serialize; the removed flag and the registry re-check inside
        // mirror the settle path's delete race (the ordered fence —
        // `orchestration::lifecycle::fence_root` — flags the root removed
        // and fences its collection before the records are removed).
        let _persistence = root.persistence.lock().unwrap_or_else(|e| e.into_inner());
        if root.chat_id.is_empty()
            || root.is_removed()
            || !runtime
                .chats
                .read()
                .unwrap_or_else(|error| error.into_inner())
                .iter()
                .any(|chat| chat.id == root_chat_id)
        {
            return;
        }
        // The calls already on disk — by request id — are the ones a
        // re-booking must not bill twice. An unreadable ledger skips the
        // guard rather than the booking: bookkeeping never blocks.
        let mut booked: BTreeSet<String> = match load_records(&root.data_dir, &root.chat_id) {
            Ok(records) => records
                .iter()
                .filter_map(|record| record.request_id.clone())
                .collect(),
            Err(reason) => {
                tracing::warn!(
                    target: "holt::usage",
                    %reason,
                    "could not read the root ledger before a task booking; booking without dedup"
                );
                BTreeSet::new()
            }
        };
        let fresh: Vec<UsageRecord> = records
            .into_iter()
            .filter(|record| match &record.request_id {
                Some(request_id) => booked.insert(request_id.clone()),
                None => true,
            })
            .collect();
        if fresh.is_empty() {
            return;
        }
        {
            let mut totals = root.usage_totals.lock().unwrap_or_else(|e| e.into_inner());
            for record in &fresh {
                totals.add_record(record);
            }
        }
        if let Err(error) = append_records(&root.data_dir, &root.chat_id, &fresh) {
            tracing::warn!(target: "holt::usage", %error, "task usage ledger append failed");
        }
    }
    publish(&root);
}

/// Book an auxiliary main-agent call's records (busy-time reply or review
/// check, §3.4/§3.7) into the root chat ledger. The records keep their
/// per-call request ids for unique billing; their kind is restamped so the
/// usage frame and ledger show the source. Fire-and-forget like every
/// booking, with the same root-deletion and dedupe guards as task usage.
pub(crate) fn book_auxiliary_usage(
    runtime: &crate::agent::AgentRuntime,
    root_chat_id: &str,
    kind: UsageKind,
    task_id: Option<&str>,
    run_id: Option<&str>,
    mut records: Vec<UsageRecord>,
) {
    if records.is_empty() {
        return;
    }
    for record in &mut records {
        record.kind = kind;
        record.task_id = task_id.map(str::to_string);
        record.run_id = run_id.map(str::to_string);
    }
    let Some(root) = runtime.live_chat(root_chat_id) else {
        tracing::warn!(
            target: "holt::usage",
            root_chat_id,
            "dropping an auxiliary usage batch: the root chat is gone"
        );
        return;
    };
    {
        let _persistence = root.persistence.lock().unwrap_or_else(|e| e.into_inner());
        if root.chat_id.is_empty()
            || root.is_removed()
            || !runtime
                .chats
                .read()
                .unwrap_or_else(|error| error.into_inner())
                .iter()
                .any(|chat| chat.id == root_chat_id)
        {
            return;
        }
        let mut booked: BTreeSet<String> = match load_records(&root.data_dir, &root.chat_id) {
            Ok(records) => records
                .iter()
                .filter_map(|record| record.request_id.clone())
                .collect(),
            Err(reason) => {
                tracing::warn!(
                    target: "holt::usage",
                    %reason,
                    "could not read the root ledger before an auxiliary booking; booking without dedup"
                );
                BTreeSet::new()
            }
        };
        let fresh: Vec<UsageRecord> = records
            .into_iter()
            .filter(|record| match &record.request_id {
                Some(request_id) => booked.insert(request_id.clone()),
                None => true,
            })
            .collect();
        if fresh.is_empty() {
            return;
        }
        {
            let mut totals = root.usage_totals.lock().unwrap_or_else(|e| e.into_inner());
            for record in &fresh {
                totals.add_record(record);
            }
        }
        if let Err(error) = append_records(&root.data_dir, &root.chat_id, &fresh) {
            tracing::warn!(target: "holt::usage", %error, "auxiliary usage ledger append failed");
        }
    }
    publish(&root);
}

/// Per-task totals read back from a root chat's ledger — the reference
/// summary a task list renders (§3.7: 列表按引用汇总): the ledger holds
/// each record once, and a task's spend is the grouped view of the records
/// stamped with its id, never a second ledger. Tasks with no booked record
/// are absent; the map's gross values sum to exactly the root ledger's
/// task-attributed increment. Strictly read-only: a damaged ledger is
/// skipped with a warning, never quarantined from here. The task-list
/// frames (`WatchChatTasks`) fill each row's usage from this.
pub(crate) fn task_usage_totals(
    data_dir: &Path,
    root_chat_id: &str,
) -> BTreeMap<String, UsageTotals> {
    let mut by_task: BTreeMap<String, UsageTotals> = BTreeMap::new();
    let records = match load_records(data_dir, root_chat_id) {
        Ok(records) => records,
        Err(reason) => {
            tracing::warn!(target: "holt::usage", %reason, "skipping a damaged usage ledger");
            return by_task;
        }
    };
    for record in records {
        if let Some(task_id) = record.task_id.clone() {
            by_task.entry(task_id).or_default().add_record(&record);
        }
    }
    by_task
}

/// The completed round-trips observed through a metered transport — one
/// event stream per request, its result read (without consuming) once the
/// round-trip finished. Streams that never finished (a cancelled or hung
/// request the provider never reported on) stay pending and book nothing.
pub(crate) type Billing =
    Arc<Mutex<Vec<holt_core::ai::utils::event_stream::AssistantMessageEventStream>>>;

/// Wrap a transport so every request it serves is observed: the stream is
/// cloned into the billing vector before it flows back, results included —
/// the metering bypass subagent delegations (and, through them, the
/// children's own Compaction and auto-review calls) ride.
pub(crate) fn metered_stream(source: StreamFn) -> (StreamFn, Billing) {
    let billing = Billing::default();
    let tasks = billing.clone();
    let stream: StreamFn = Arc::new(move |model, context, options| {
        let stream = source(model, context, options)?;
        tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(stream.clone());
        Ok(stream)
    });
    (stream, billing)
}

/// Delete-time choreography: archive first, then remove. The chat's whole
/// ledger segment — every readable record, restamped with its chat id —
/// appends to the device-level archive (only ever growing), and then the
/// per-chat file and its `.corrupt` siblings go. Archiving is best-effort:
/// a failure logs and the delete proceeds — bookkeeping never blocks it.
pub(crate) fn archive_and_delete(data_dir: &Path, chat_id: &str) {
    let Some(path) = usage_path(data_dir, chat_id) else {
        return;
    };
    match load_records(data_dir, chat_id) {
        Ok(records) if !records.is_empty() => {
            let mut stamped = records;
            for record in &mut stamped {
                record.chat_id = Some(chat_id.to_string());
            }
            if let Err(error) = append_lines(&archive_path(data_dir), &stamped) {
                tracing::warn!(target: "holt::usage", %error, chat_id, "usage archive append failed");
            }
        }
        Ok(_) => {}
        Err(reason) => {
            tracing::warn!(target: "holt::usage", %reason, chat_id, "damaged usage ledger was not archived")
        }
    }
    let _ = std::fs::remove_file(&path);
    let prefix = format!("{chat_id}.jsonl");
    if let Some(dir) = path.parent()
        && let Ok(entries) = dir.read_dir()
    {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with(&prefix)
                && name.to_string_lossy().ends_with(".corrupt")
            {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use holt_core::ai::types::{JsF64, ToolResultMessage, Usage};

    fn record(kind: UsageKind, input: u64, output: u64) -> UsageRecord {
        UsageRecord {
            kind,
            provider: "openai".into(),
            model: "openai/gpt-5.4".into(),
            message_id: Some("m-1".into()),
            turn_outcome: (kind == UsageKind::Turn).then_some(TurnOutcome::Succeeded),
            input,
            output,
            cache_read: 0,
            cache_write: 0,
            cache_write_1h: None,
            reasoning: None,
            cost: UsageCost {
                input: JsF64(0.001),
                output: JsF64(0.002),
                ..Default::default()
            },
            timestamp: 1_700_000_000_000,
            subagent_doc_id: None,
            task_id: None,
            run_id: None,
            request_id: None,
            chat_id: None,
        }
    }

    fn temp_dir() -> PathBuf {
        std::env::temp_dir().join(format!("holt-usage-{}", uuid::Uuid::new_v4()))
    }

    /// One kind's replayed sums — what a consumer (the frame) filters the
    /// totals by.
    fn sum(totals: &UsageTotals, kind: UsageKind) -> TokenSum {
        totals.by_kind.get(&kind).copied().unwrap_or_default()
    }

    #[test]
    fn the_frames_kind_keys_match_the_serialized_record_kinds() {
        // The frame's `byKind` map is keyed by hand while a record's `kind`
        // rides serde: the two must never drift apart.
        for kind in [
            UsageKind::Turn,
            UsageKind::Subagent,
            UsageKind::Compaction,
            UsageKind::AutoReview,
            UsageKind::Title,
        ] {
            assert_eq!(
                serde_json::to_value(kind).unwrap(),
                serde_json::json!(kind.kind_key()),
                "a frame key must match the record's own kind spelling"
            );
        }
    }

    #[test]
    fn records_serialize_camel_case_with_kebab_kinds() {
        let turn = serde_json::to_value(record(UsageKind::Turn, 1, 2)).unwrap();
        assert_eq!(turn["kind"], "turn");
        assert_eq!(turn["turnOutcome"], "succeeded");
        assert_eq!(turn["messageId"], "m-1");
        assert_eq!(turn["cacheRead"], 0);
        assert!(turn.get("cacheWrite1h").is_none());
        assert!(turn.get("reasoning").is_none());
        assert!(turn.get("subagentDocId").is_none());
        assert!(turn.get("taskId").is_none());
        assert!(turn.get("runId").is_none());
        assert!(turn.get("requestId").is_none());
        assert!(turn.get("chatId").is_none());
        assert_eq!(turn["cost"]["input"], 0.001);

        // Non-Turn records carry no outcome; subagent records carry the
        // child doc id.
        let subagent = UsageRecord {
            message_id: None,
            turn_outcome: None,
            subagent_doc_id: Some("chat-1--sub--abc".into()),
            ..record(UsageKind::Subagent, 3, 4)
        };
        let line = serde_json::to_value(&subagent).unwrap();
        assert_eq!(line["kind"], "subagent");
        assert!(line.get("turnOutcome").is_none());
        assert_eq!(line["subagentDocId"], "chat-1--sub--abc");
        // The JSON shape round-trips losslessly.
        let round_tripped =
            serde_json::to_value(serde_json::from_value::<UsageRecord>(line.clone()).unwrap())
                .unwrap();
        assert_eq!(line, round_tripped);

        let review = serde_json::to_value(record(UsageKind::AutoReview, 5, 6)).unwrap();
        assert_eq!(review["kind"], "auto-review");
        assert!(review.get("turnOutcome").is_none());
    }

    #[test]
    fn replay_restores_per_kind_sums_and_the_gross_total() {
        let dir = temp_dir();
        append_records(
            &dir,
            "chat-1",
            &[
                record(UsageKind::Turn, 100, 10),
                UsageRecord {
                    cache_read: 7,
                    cache_write: 5,
                    cache_write_1h: Some(3),
                    reasoning: Some(2),
                    ..record(UsageKind::Turn, 1, 1)
                },
                record(UsageKind::Compaction, 50, 5),
                record(UsageKind::Title, 20, 2),
            ],
        )
        .unwrap();
        let totals = warm_totals(&dir, "chat-1");
        let turns = sum(&totals, UsageKind::Turn);
        assert_eq!((turns.input, turns.output), (101, 11));
        assert_eq!(turns.cache_read, 7);
        assert_eq!(turns.cache_write, 5);
        assert_eq!(turns.cache_write_1h, Some(3));
        assert_eq!(turns.reasoning, Some(2));
        assert_eq!(sum(&totals, UsageKind::Compaction).input, 50);
        assert_eq!(sum(&totals, UsageKind::Title).input, 20);
        assert_eq!(sum(&totals, UsageKind::Subagent), TokenSum::default());
        // Gross: every field of every kind's four headline tokens.
        assert_eq!(totals.gross, 101 + 11 + 7 + 5 + 50 + 5 + 20 + 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_truncated_tail_is_tolerated_and_a_damaged_header_is_quarantined() {
        let dir = temp_dir();
        append_records(&dir, "chat-1", &[record(UsageKind::Turn, 1, 1)]).unwrap();
        let path = usage_path(&dir, "chat-1").unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.extend_from_slice(b"{\"kind\":\"tur");
        std::fs::write(&path, &bytes).unwrap();
        // The crash-mid-append shape: the complete record replays, the
        // partial line is treated as absent, and nothing is quarantined.
        assert_eq!(load_records(&dir, "chat-1").unwrap().len(), 1);
        assert_eq!(sum(&warm_totals(&dir, "chat-1"), UsageKind::Turn).input, 1);

        // A garbage header is the damaged shape: the file is set aside with
        // a timestamped, never-overwritten name, and the totals restart
        // from zero.
        std::fs::write(&path, "garbage, not a header\n").unwrap();
        assert_eq!(warm_totals(&dir, "chat-1"), UsageTotals::default());
        let aside: Vec<String> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("chat-1.jsonl") && name.ends_with(".corrupt"))
            .collect();
        assert_eq!(aside.len(), 1, "{aside:?}");
        assert!(!path.exists(), "the damaged file was renamed, not copied");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_unknown_version_is_quarantined_too() {
        let dir = temp_dir();
        std::fs::create_dir_all(dir.join("usage")).unwrap();
        std::fs::write(
            dir.join("usage/chat-1.jsonl"),
            "{\"version\":99}\n{\"kind\":\"turn\"}\n",
        )
        .unwrap();
        assert!(load_records(&dir, "chat-1").is_err());
        assert_eq!(warm_totals(&dir, "chat-1"), UsageTotals::default());
        assert!(!dir.join("usage/chat-1.jsonl").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A retired kind's ledger lines skip with a warning — they never
    /// block the ledger's other records or a startup.
    #[test]
    fn a_retired_kinds_lines_skip_without_blocking_the_ledger() {
        let dir = temp_dir();
        append_records(&dir, "chat-1", &[record(UsageKind::Turn, 5, 1)]).unwrap();
        let path = usage_path(&dir, "chat-1").unwrap();
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(
            b"{\"kind\":\"retired-kind\",\"provider\":\"any\",\"model\":\"any\",\"input\":330,\"output\":34,\"cacheRead\":0,\"cacheWrite\":0,\"cost\":{\"input\":0.0,\"output\":0.0,\"cacheRead\":0.0,\"cacheWrite\":0.0},\"timestamp\":1}\n",
        )
        .unwrap();
        drop(file);
        append_records(&dir, "chat-1", &[record(UsageKind::Turn, 7, 2)]).unwrap();
        let loaded = load_records(&dir, "chat-1").unwrap();
        assert_eq!(
            loaded.iter().map(|record| record.kind).collect::<Vec<_>>(),
            vec![UsageKind::Turn, UsageKind::Turn],
            "the retired line drops, its neighbors replay"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn appending_after_a_missing_final_newline_repairs_the_boundary() {
        let dir = temp_dir();
        append_records(&dir, "chat-1", &[record(UsageKind::Turn, 1, 1)]).unwrap();
        let path = usage_path(&dir, "chat-1").unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes.pop(), Some(b'\n'));
        std::fs::write(&path, &bytes).unwrap();

        append_records(&dir, "chat-1", &[record(UsageKind::Turn, 2, 2)]).unwrap();
        let loaded = load_records(&dir, "chat-1").unwrap();
        assert_eq!(loaded.len(), 2);
        // The earlier bytes are kept verbatim ahead of the repair newline.
        assert!(std::fs::read(&path).unwrap().starts_with(&bytes));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn unsafe_and_reserved_ids_neither_read_nor_write() {
        let dir = temp_dir();
        append_records(&dir, "../escape", &[record(UsageKind::Turn, 1, 1)]).unwrap();
        assert!(load_records(&dir, "../escape").unwrap().is_empty());
        // `archive` is the device stream's own name — a chat so named keeps
        // no per-chat ledger rather than writing the archive as its own.
        append_records(&dir, "archive", &[record(UsageKind::Turn, 1, 1)]).unwrap();
        assert!(load_records(&dir, "archive").unwrap().is_empty());
        assert!(!dir.join("usage/archive.jsonl").exists());
        match dir.join("usage").read_dir() {
            Ok(mut entries) => assert!(entries.next().is_none()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("unreadable usage dir: {error}"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The archive's raw lines — the reserved `archive` id never resolves
    /// through `usage_path`, so the device stream is read straight off disk.
    fn read_archive(dir: &Path) -> Vec<UsageRecord> {
        let text = std::fs::read_to_string(dir.join("usage/archive.jsonl")).unwrap();
        text.lines()
            .skip(1) // the version header
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn deleting_a_chat_archives_its_whole_segment_then_removes_the_files() {
        let dir = temp_dir();
        let original = record(UsageKind::Turn, 100, 10);
        append_records(&dir, "chat-1", std::slice::from_ref(&original)).unwrap();
        append_records(&dir, "chat-2", &[record(UsageKind::Title, 5, 1)]).unwrap();
        // A quarantined sibling of the same chat dies with the chat.
        std::fs::write(dir.join("usage/chat-1.jsonl.123.corrupt"), "junk").unwrap();

        archive_and_delete(&dir, "chat-1");

        // The device stream carries the chat-attributed segment, losslessly.
        let archived = read_archive(&dir);
        assert_eq!(archived.len(), 1);
        assert_eq!(archived[0].chat_id.as_deref(), Some("chat-1"));
        assert_eq!(archived[0].kind, UsageKind::Turn);
        assert_eq!(archived[0].input, 100);
        assert_eq!(archived[0].output, 10);
        assert_eq!(archived[0].timestamp, original.timestamp);
        assert_eq!(archived[0].cost.input, original.cost.input);

        // The chat's files are gone; other chats keep theirs.
        assert!(!dir.join("usage/chat-1.jsonl").exists());
        assert!(!dir.join("usage/chat-1.jsonl.123.corrupt").exists());
        assert!(dir.join("usage/chat-2.jsonl").exists());

        // Archiving again (a second segment for another chat) appends — the
        // stream only ever grows.
        archive_and_delete(&dir, "chat-2");
        assert_eq!(read_archive(&dir).len(), 2);
        assert!(!dir.join("usage/chat-2.jsonl").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn settling_a_turn_drains_the_buffer_into_one_stamped_batch() {
        let dir = temp_dir();
        let chat = ChatRuntime::load(&dir, "chat-1", "device");
        chat.usage_pending
            .lock()
            .unwrap()
            .push(record(UsageKind::Turn, 10, 1));
        chat.usage_pending
            .lock()
            .unwrap()
            .push(record(UsageKind::Turn, 20, 2));

        settle_turn(&chat, "m-1", TurnOutcome::Failed);

        let settled = load_records(&dir, "chat-1").unwrap();
        assert_eq!(settled.len(), 2);
        assert!(settled.iter().all(|record| {
            record.message_id.as_deref() == Some("m-1")
                && record.turn_outcome == Some(TurnOutcome::Failed)
        }));
        // The buffer is spent: a later settle writes nothing new.
        assert!(chat.usage_pending.lock().unwrap().is_empty());
        settle_turn(&chat, "m-2", TurnOutcome::Succeeded);
        assert_eq!(load_records(&dir, "chat-1").unwrap().len(), 2);
        // Totals warmed from the settled batch, replay agrees.
        assert_eq!(chat.usage_totals.lock().unwrap().gross, 33);
        assert_eq!(warm_totals(&dir, "chat-1").gross, 33);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_record_outside_the_turn_model_appends_immediately() {
        let dir = temp_dir();
        let chat = ChatRuntime::load(&dir, "chat-1", "device");
        record_immediate(&chat, record(UsageKind::Title, 30, 3));
        let booked = load_records(&dir, "chat-1").unwrap();
        assert_eq!(booked.len(), 1);
        assert_eq!(booked[0].kind, UsageKind::Title);
        assert!(booked[0].turn_outcome.is_none());
        assert_eq!(
            sum(&chat.usage_totals.lock().unwrap(), UsageKind::Title).input,
            30
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn settling_stamps_only_the_turns_own_records() {
        let dir = temp_dir();
        let chat = ChatRuntime::load(&dir, "chat-1", "device");
        let mut compaction = record(UsageKind::Compaction, 40, 4);
        compaction.message_id = None;
        compaction.turn_outcome = None;
        chat.usage_pending
            .lock()
            .unwrap()
            .extend([record(UsageKind::Turn, 10, 1), compaction]);

        settle_turn(&chat, "m-1", TurnOutcome::Interrupted);

        let settled = load_records(&dir, "chat-1").unwrap();
        assert_eq!(settled.len(), 2);
        assert_eq!(
            (settled[0].message_id.as_deref(), settled[0].turn_outcome),
            (Some("m-1"), Some(TurnOutcome::Interrupted)),
            "the Turn's own record carries the stamp"
        );
        assert_eq!(
            (settled[1].message_id.as_deref(), settled[1].turn_outcome),
            (None, None),
            "a batched Compaction record keeps its kind-only attribution"
        );
        // Totals span both kinds.
        assert_eq!(chat.usage_totals.lock().unwrap().gross, 55);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_tool_results_usage_merges_into_its_round_trip() {
        let dir = temp_dir();
        let chat = ChatRuntime::load(&dir, "chat-1", "device");
        chat.usage_pending
            .lock()
            .unwrap()
            .push(record(UsageKind::Turn, 10, 1));
        let billed = ToolResultMessage {
            tool_call_id: "c-1".into(),
            tool_name: "bash".into(),
            usage: Some(Usage {
                input: 5,
                output: 2,
                cache_read: 1,
                ..Default::default()
            }),
            ..Default::default()
        };
        merge_tool_result(&chat, &billed);
        let merged = chat.usage_pending.lock().unwrap();
        assert_eq!(merged.len(), 1, "same round-trip, one record");
        assert_eq!(
            (merged[0].input, merged[0].output, merged[0].cache_read),
            (15, 3, 1)
        );

        // The delegation result carries the child's total — booked per
        // round-trip as subagent records, never merged into the parent's.
        let spawn = ToolResultMessage {
            tool_name: "Agent".into(),
            usage: Some(Usage {
                input: 100,
                ..Default::default()
            }),
            ..Default::default()
        };
        merge_tool_result(&chat, &spawn);
        assert_eq!(merged[0].input, 15);
    }

    /// An auto-review pass of the same round buffers its record between the
    /// assistant message and the tool result. The merge must reach past it
    /// to the round's Turn record — merging into the last record would land
    /// a tool result's usage on the reviewer's.
    #[test]
    fn a_tool_result_merges_past_an_interleaved_review_record() {
        let dir = temp_dir();
        let chat = ChatRuntime::load(&dir, "chat-1", "device");
        chat.usage_pending.lock().unwrap().extend([
            record(UsageKind::Turn, 10, 1),
            record(UsageKind::AutoReview, 90, 9),
        ]);
        let billed = ToolResultMessage {
            tool_call_id: "c-1".into(),
            tool_name: "bash".into(),
            usage: Some(Usage {
                input: 5,
                ..Default::default()
            }),
            ..Default::default()
        };

        merge_tool_result(&chat, &billed);

        let pending = chat.usage_pending.lock().unwrap();
        assert_eq!(pending.len(), 2);
        let by_kind = |kind| pending.iter().find(|record| record.kind == kind).unwrap();
        assert_eq!(by_kind(UsageKind::Turn).input, 15, "the round-trip took it");
        assert_eq!(
            by_kind(UsageKind::AutoReview).input,
            90,
            "the reviewer's record is untouched"
        );
        drop(pending);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn capture_builds_a_turn_record_from_the_assistant_report() {
        let message = AssistantMessage {
            provider: "openai".into(),
            model: "openai/gpt-5.4".into(),
            usage: Usage {
                input: 100,
                output: 10,
                cache_read: 7,
                cache_write: 5,
                cache_write_1h: Some(3),
                reasoning: Some(2),
                cost: UsageCost {
                    input: JsF64(0.25),
                    ..Default::default()
                },
                ..Default::default()
            },
            timestamp: 1_700_000_000_123,
            ..Default::default()
        };
        let built = UsageRecord::from_message(UsageKind::Turn, &message);
        assert_eq!(built.kind, UsageKind::Turn);
        assert_eq!(built.provider, "openai");
        assert_eq!(built.model, "openai/gpt-5.4");
        assert_eq!(built.input, 100);
        assert_eq!(built.cache_read, 7);
        assert_eq!(built.cache_write_1h, Some(3));
        assert_eq!(built.reasoning, Some(2));
        assert_eq!(built.cost.input, JsF64(0.25));
        assert_eq!(built.timestamp, 1_700_000_000_123);
        assert!(built.message_id.is_none());
        assert!(built.turn_outcome.is_none());
    }

    /// A round-trip that failed before the provider reported (a 429, an auth
    /// rejection, a refused connection) arrives with an all-zero usage. It
    /// still books — the errored answer is the Turn's own round-trip — but it
    /// must not become the occupancy numerator: zero is "no report", and
    /// taking it would print an empty context over a chat that still holds
    /// its History.
    #[test]
    fn a_failed_round_trip_reporting_nothing_leaves_the_numerator_alone() {
        let dir = temp_dir();
        let chat = ChatRuntime::load(&dir, "chat-1", "device");
        let measured = AssistantMessage {
            usage: Usage {
                input: 700,
                output: 70,
                cache_read: 7,
                cache_write: 3,
                ..Default::default()
            },
            ..Default::default()
        };
        capture_round_trip(&chat, &measured);
        assert_eq!(
            chat.usage_last_report.lock().unwrap().unwrap().tokens(),
            710
        );

        let rate_limited = AssistantMessage {
            stop_reason: holt_core::ai::types::StopReason::Error,
            error_message: Some("429 rate_limit_error".into()),
            ..Default::default()
        };
        capture_round_trip(&chat, &rate_limited);
        assert_eq!(
            chat.usage_last_report.lock().unwrap().unwrap().tokens(),
            710,
            "the 429's empty report must not overwrite the measured one"
        );
        // The round-trip itself still books, zeros and all.
        assert_eq!(chat.usage_pending.lock().unwrap().len(), 2);

        // With no report yet, an empty one is still no report: the frame has
        // to keep saying "estimated" rather than claim a measured zero.
        let fresh = ChatRuntime::load(&dir, "chat-2", "device");
        capture_round_trip(&fresh, &rate_limited);
        assert!(fresh.usage_last_report.lock().unwrap().is_none());
        let frame = watch_snapshot(&fresh);
        assert!(frame.occupancy.estimated);
    }

    fn prompt_with(rules: &[(&str, &str)], skills: bool) -> String {
        let mut prompt = String::from("Base instructions.");
        for (path, body) in rules {
            prompt.push_str(&format!("\n\nProject instructions from {path}:\n{body}"));
        }
        if skills {
            prompt.push_str(
                "\n\nThe following skills provide specialized instructions for specific tasks.\n\
                 <available_skills>\n  <skill>\n    <name>demo</name>\n  </skill>\n\
                 </available_skills>",
            );
        }
        prompt
    }

    /// Every file on the walk is its own row with its own text — the second
    /// and later files must not be sliced against the first file's offsets.
    #[test]
    fn project_instructions_extract_each_file_whole() {
        let prompt = prompt_with(
            &[
                ("/repo/AGENTS.md", "Root rules."),
                ("/repo/crate/AGENTS.md", "Leaf rules."),
            ],
            true,
        );
        let entries = project_instructions_entries(&prompt);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name.as_deref(), Some("/repo/AGENTS.md"));
        assert_eq!(entries[0].content, "Root rules.");
        assert_eq!(entries[1].name.as_deref(), Some("/repo/crate/AGENTS.md"));
        assert_eq!(entries[1].content, "Leaf rules.");
        // The skills advertisement follows the rules: it belongs to the
        // skills row, not to the last AGENTS.md row.
        for entry in &entries {
            assert!(!entry.content.contains("<available_skills>"));
        }
        assert!(
            entries
                .iter()
                .map(|entry| entry.estimated_tokens)
                .sum::<u64>()
                < holt_core::ai::utils::estimate::estimate_text_tokens(&prompt)
        );
    }

    #[test]
    fn project_instructions_absent_and_empty_prompts_yield_no_rows() {
        assert!(project_instructions_entries("").is_empty());
        assert!(project_instructions_entries("Base only.").is_empty());
        let entries = project_instructions_entries(&prompt_with(&[("/repo/AGENTS.md", "")], false));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].content, "");
    }

    #[test]
    fn project_instructions_stop_before_plan_mode_without_skills() {
        for body in ["Leaf rules.", "Leaf rules.\n"] {
            let mut prompt = prompt_with(&[("/repo/AGENTS.md", body)], false);
            prompt.push('\n');
            prompt.push_str(&crate::plan_mode::planning_system_block());

            let entries = project_instructions_entries(&prompt);
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].content, "Leaf rules.");
        }
    }

    /// The category rows partition the prompt: the System prompt row plus its
    /// children add up to the prompt's own estimate, never more.
    #[test]
    fn prompt_children_partition_the_system_prompt_tokens() {
        let prompt = prompt_with(
            &[
                (
                    "/repo/AGENTS.md",
                    "Root rules that are long enough to matter.",
                ),
                ("/repo/crate/AGENTS.md", "Leaf rules."),
            ],
            true,
        );
        let children = prompt_children_entries(&prompt);
        let kinds: Vec<_> = children.iter().map(|entry| entry.kind).collect();
        assert_eq!(
            kinds[0],
            holt_proto::ChatContextEntryKind::ProjectInstructions
        );
        assert_eq!(
            kinds.last(),
            Some(&holt_proto::ChatContextEntryKind::Skills)
        );
        let child_tokens: u64 = children.iter().map(|entry| entry.estimated_tokens).sum();
        let system = system_prompt_entry(&prompt, &children);
        assert_eq!(system.content, prompt);
        assert_eq!(
            system.estimated_tokens + child_tokens,
            holt_core::ai::utils::estimate::estimate_text_tokens(&prompt)
        );
        assert!(system.estimated_tokens > 0);
    }

    // -----------------------------------------------------------------
    // MCP tool loading states
    // -----------------------------------------------------------------

    fn core_tool(name: &str, description: &str) -> Tool {
        Tool {
            name: name.to_string(),
            description: description.to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "q": { "type": "string" } }
            }),
            constrained_sampling: None,
        }
    }

    fn agent_tool(name: &str, description: &str) -> holt_core::agent::types::AgentTool {
        holt_core::agent::types::AgentTool {
            name: name.to_string(),
            label: name.to_string(),
            description: description.to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "q": { "type": "string" } }
            }),
            constrained_sampling: None,
            prepare_arguments: None,
            execution_mode: None,
            execute: Arc::new(|_, _, _, _| {
                Box::pin(async { Ok(holt_core::agent::types::AgentToolResult::default()) })
            }),
        }
    }

    /// A provider that keeps marked tools out of the static list.
    fn delaying_model() -> Model {
        Model {
            id: "gpt-test".to_string(),
            api: "openai-responses".to_string(),
            provider: "openai".to_string(),
            compat: Some(holt_core::ai::types::ModelCompat {
                supports_additional_tools: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// A provider that sends every schema in the static list.
    fn non_delaying_model() -> Model {
        Model {
            id: "gemini-test".to_string(),
            api: "google-generative-ai".to_string(),
            provider: "google".to_string(),
            ..Default::default()
        }
    }

    fn loader_result(call_id: &str, names: &[&str]) -> Message {
        Message::ToolResult(Box::new(ToolResultMessage {
            tool_call_id: call_id.to_string(),
            tool_name: crate::mcp::LOADER_TOOL_NAME.to_string(),
            added_tool_names: Some(names.iter().map(|name| name.to_string()).collect()),
            is_error: false,
            ..Default::default()
        }))
    }

    fn snapshot_with(
        model: &Model,
        tools: &[(&str, &str)],
        extra: Vec<Message>,
    ) -> holt_proto::ChatContextSnapshot {
        snapshot_with_builtin(model, tools, extra, true)
    }

    /// `include_builtin: false` leaves only the marked MCP tools in the
    /// static list — Anthropic's all-marked fallback, which moves them all
    /// back out of deferral.
    fn snapshot_with_builtin(
        model: &Model,
        tools: &[(&str, &str)],
        extra: Vec<Message>,
        include_builtin: bool,
    ) -> holt_proto::ChatContextSnapshot {
        let mounted: Vec<_> = tools
            .iter()
            .map(|(name, description)| agent_tool(name, description))
            .collect();
        let mut messages = crate::mcp::bootstrap_messages(&mounted, model);
        messages.extend(extra);
        let mut core_tools: Vec<Tool> = tools
            .iter()
            .map(|(name, description)| core_tool(name, description))
            .collect();
        if include_builtin {
            core_tools.push(core_tool("read", "Read a file."));
        }
        let context = Context {
            system_prompt: None,
            messages,
            tools: Some(core_tools),
        };
        context_snapshot(model, &context, "/tmp")
    }

    fn state_of(
        snapshot: &holt_proto::ChatContextSnapshot,
        name: &str,
    ) -> Option<holt_proto::ToolLoadingState> {
        mcp_child(snapshot, name).tool_loading_state
    }

    fn mcp_child<'a>(
        snapshot: &'a holt_proto::ChatContextSnapshot,
        name: &str,
    ) -> &'a holt_proto::ChatContextEntry {
        snapshot
            .entries
            .iter()
            .filter(|entry| entry.kind == holt_proto::ChatContextEntryKind::McpServer)
            .flat_map(|entry| entry.children.iter())
            .find(|entry| entry.name.as_deref() == Some(name))
            .unwrap_or_else(|| panic!("no MCP row for {name}"))
    }

    /// A description well past the 120-character catalog cap.
    fn long_mcp_description() -> String {
        "A very long description that is much bigger than the catalog cap. ".repeat(6)
    }

    fn full_schema_tokens(name: &str, description: &str) -> u64 {
        holt_core::ai::utils::estimate::estimate_text_tokens(
            &serde_json::to_string(&core_tool(name, description)).unwrap(),
        )
    }

    /// A real loader result loads exactly the tools it names; the rest stay
    /// deferred. The loaded one counts its full schema, the deferred one only
    /// its catalog line.
    #[test]
    fn a_loader_result_marks_a_tool_loaded() {
        let model = delaying_model();
        let long = long_mcp_description();
        let snapshot = snapshot_with(
            &model,
            &[("mcp__srv__echo", &long), ("mcp__srv__fail", "Fail.")],
            vec![loader_result("call-real", &["mcp__srv__echo"])],
        );
        assert_eq!(
            state_of(&snapshot, "mcp__srv__echo"),
            Some(holt_proto::ToolLoadingState::Loaded)
        );
        assert_eq!(
            state_of(&snapshot, "mcp__srv__fail"),
            Some(holt_proto::ToolLoadingState::Deferred)
        );
        let echo = mcp_child(&snapshot, "mcp__srv__echo");
        assert_eq!(
            echo.estimated_tokens,
            full_schema_tokens("mcp__srv__echo", &long)
        );
        assert_eq!(
            echo.content,
            serde_json::to_string_pretty(&core_tool("mcp__srv__echo", &long)).unwrap()
        );
        let fail = mcp_child(&snapshot, "mcp__srv__fail");
        assert_eq!(
            fail.estimated_tokens,
            holt_core::ai::utils::estimate::estimate_text_tokens(&crate::mcp::catalog_line(
                "mcp__srv__fail",
                "Fail."
            ))
        );
        assert_eq!(
            fail.content,
            crate::mcp::catalog_line("mcp__srv__fail", "Fail.")
        );
    }

    /// The bootstrap pair names every mounted tool but loads none: it marks
    /// deferral, not loading.
    #[test]
    fn the_bootstrap_marker_alone_loads_nothing() {
        let model = delaying_model();
        let snapshot = snapshot_with(
            &model,
            &[("mcp__srv__echo", "Echo."), ("mcp__srv__fail", "Fail.")],
            Vec::new(),
        );
        assert_eq!(
            state_of(&snapshot, "mcp__srv__echo"),
            Some(holt_proto::ToolLoadingState::Deferred)
        );
        assert_eq!(
            state_of(&snapshot, "mcp__srv__fail"),
            Some(holt_proto::ToolLoadingState::Deferred)
        );
    }

    /// A provider that does not defer schemas sends every tool in full, so
    /// every MCP row is loaded and counts its full schema.
    #[test]
    fn a_model_without_deferral_loads_every_tool() {
        let model = non_delaying_model();
        let long = long_mcp_description();
        let snapshot = snapshot_with(
            &model,
            &[("mcp__srv__echo", &long), ("mcp__srv__fail", "Fail.")],
            Vec::new(),
        );
        for (name, description) in [
            ("mcp__srv__echo", long.as_str()),
            ("mcp__srv__fail", "Fail."),
        ] {
            assert_eq!(
                state_of(&snapshot, name),
                Some(holt_proto::ToolLoadingState::Loaded),
                "{name}"
            );
            assert_eq!(
                mcp_child(&snapshot, name).estimated_tokens,
                full_schema_tokens(name, description),
                "{name}"
            );
        }
    }

    /// Anthropic's all-marked fallback puts every tool back in the static
    /// list; nothing is deferred.
    #[test]
    fn every_tool_marked_makes_them_all_loaded() {
        let model = delaying_model();
        let snapshot = snapshot_with_builtin(
            &model,
            &[("mcp__srv__echo", "Echo."), ("mcp__srv__fail", "Fail.")],
            Vec::new(),
            false,
        );
        for name in ["mcp__srv__echo", "mcp__srv__fail"] {
            assert_eq!(
                state_of(&snapshot, name),
                Some(holt_proto::ToolLoadingState::Loaded),
                "{name}"
            );
        }
    }

    /// Built-in tools carry no loading state: the field only describes MCP
    /// tools.
    #[test]
    fn builtins_carry_no_loading_state() {
        let model = delaying_model();
        let context = Context {
            system_prompt: None,
            messages: Vec::new(),
            tools: Some(vec![core_tool("read", "Read a file.")]),
        };
        let snapshot = context_snapshot(&model, &context, "/tmp");
        let tools = snapshot
            .entries
            .iter()
            .find(|entry| entry.kind == holt_proto::ChatContextEntryKind::ToolDefinitions)
            .expect("tool definitions group");
        assert!(!tools.children.is_empty());
        assert!(
            tools
                .children
                .iter()
                .all(|child| child.tool_loading_state.is_none())
        );
    }

    /// A deferred tool counts and shows exactly its catalog line, not its
    /// full schema, and the group sums its children.
    #[test]
    fn a_deferred_tool_counts_only_its_catalog_line() {
        let model = delaying_model();
        let long = long_mcp_description();
        let snapshot = snapshot_with(&model, &[("mcp__srv__echo", &long)], Vec::new());
        let line = crate::mcp::catalog_line("mcp__srv__echo", &long);
        let child = mcp_child(&snapshot, "mcp__srv__echo");
        assert_eq!(
            child.estimated_tokens,
            holt_core::ai::utils::estimate::estimate_text_tokens(&line)
        );
        assert_eq!(child.content, line);
        assert!(
            child.estimated_tokens < full_schema_tokens("mcp__srv__echo", &long),
            "the catalog line is smaller than the full schema"
        );
        let group = snapshot
            .entries
            .iter()
            .find(|entry| entry.kind == holt_proto::ChatContextEntryKind::McpServer)
            .expect("MCP group");
        assert_eq!(
            group.estimated_tokens,
            group
                .children
                .iter()
                .map(|tool| tool.estimated_tokens)
                .sum::<u64>()
        );
    }

    /// The bootstrap result row keeps the whole catalog text but gives the
    /// deferred rows' share back, so the catalog is counted once.
    #[test]
    fn the_catalog_is_counted_once() {
        let model = delaying_model();
        let long = long_mcp_description();
        let mounted = vec![
            agent_tool("mcp__srv__echo", &long),
            agent_tool("mcp__srv__fail", "Fail."),
        ];
        let messages = crate::mcp::bootstrap_messages(&mounted, &model);
        let bootstrap_result = messages[1].clone();
        let original = holt_core::ai::utils::estimate::estimate_message_tokens(&bootstrap_result);
        let context = Context {
            system_prompt: None,
            messages,
            tools: Some(vec![
                core_tool("mcp__srv__echo", &long),
                core_tool("mcp__srv__fail", "Fail."),
                core_tool("read", "Read a file."),
            ]),
        };
        let snapshot = context_snapshot(&model, &context, "/tmp");
        let row = snapshot
            .entries
            .iter()
            .find(|entry| entry.id == "message-1")
            .expect("the bootstrap result row");
        assert_eq!(
            row.content,
            message_content(&bootstrap_result),
            "the row still shows the full catalog text"
        );
        assert!(row.estimated_tokens <= original);
        let deferred: Vec<_> = snapshot
            .entries
            .iter()
            .filter(|entry| entry.kind == holt_proto::ChatContextEntryKind::McpServer)
            .flat_map(|entry| entry.children.iter())
            .filter(|tool| tool.tool_loading_state == Some(holt_proto::ToolLoadingState::Deferred))
            .collect();
        assert_eq!(deferred.len(), 2);
        let deferred_tokens: u64 = deferred.iter().map(|tool| tool.estimated_tokens).sum();
        assert!(
            row.estimated_tokens + deferred_tokens <= original + deferred.len() as u64,
            "each catalog line rounds up at most one token; more means it was counted twice"
        );
    }

    // ------------------------------------------------------------------
    // Task attribution (dynamic-orchestration slice ①, task 08): the
    // task/run/request stamps, the root-ledger booking entry, and the
    // per-call dedup behind "续聊不搬运旧子调用用量" and "同一调用只算
    // 一次".
    // ------------------------------------------------------------------

    use crate::test_rpc::{Fixture, ScriptedProvider, ScriptedReply};
    use holt_rpc::{RpcReply, RpcService as _, methods};

    /// An old ledger — every line written before task attribution existed —
    /// replays unchanged: no stamp, no dedup, totals exactly as written.
    #[test]
    fn orchestration_usage_an_old_ledger_loads_with_task_attribution_left_empty() {
        let dir = temp_dir();
        std::fs::create_dir_all(dir.join("usage")).unwrap();
        // The exact line shapes the pre-task ledger wrote: no taskId, no
        // runId, no requestId.
        std::fs::write(
            dir.join("usage/chat-1.jsonl"),
            concat!(
                "{\"version\":1}\n",
                "{\"kind\":\"turn\",\"provider\":\"openai\",\"model\":\"gpt-5.4\",",
                "\"messageId\":\"m-1\",\"turnOutcome\":\"succeeded\",",
                "\"input\":100,\"output\":10,\"cacheRead\":0,\"cacheWrite\":0,",
                "\"cost\":{\"input\":0.001,\"output\":0.002,\"cacheRead\":0.0,",
                "\"cacheWrite\":0.0,\"total\":0.003},\"timestamp\":1700000000000}\n",
                "{\"kind\":\"subagent\",\"provider\":\"openai\",\"model\":\"gpt-5.4\",",
                "\"input\":500,\"output\":50,\"cacheRead\":0,\"cacheWrite\":0,",
                "\"cost\":{\"input\":0.01,\"output\":0.02,\"cacheRead\":0.0,",
                "\"cacheWrite\":0.0,\"total\":0.03},\"timestamp\":1700000000001,",
                "\"subagentDocId\":\"chat-1--sub--doc-1\"}\n",
            ),
        )
        .unwrap();

        let records = load_records(&dir, "chat-1").unwrap();
        assert_eq!(records.len(), 2, "both old lines replay");
        assert!(
            records.iter().all(|record| record.task_id.is_none()
                && record.run_id.is_none()
                && record.request_id.is_none()),
            "the old records carry no task attribution: {records:?}"
        );
        let totals = warm_totals(&dir, "chat-1");
        assert_eq!(totals.gross, 110 + 550, "{totals:?}");
        assert_eq!(totals.records, 2);
        assert_eq!(sum(&totals, UsageKind::Subagent).input, 500);

        // The old lines re-serialize without the new keys: the records
        // already stored keep their exact wire shape.
        for record in &records {
            let line = serde_json::to_string(record).unwrap();
            assert!(!line.contains("taskId"), "{line}");
            assert!(!line.contains("runId"), "{line}");
            assert!(!line.contains("requestId"), "{line}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A duplicate ledger line — the shape a re-booking that bypassed the
    /// in-process guard leaves behind across a crash — replays once: the
    /// ledger keeps the raw lines, the reader keeps one record per real
    /// call, and two real calls still replay separately.
    #[test]
    fn orchestration_usage_a_duplicated_ledger_line_replays_once() {
        use std::io::Write as _;

        let dir = temp_dir();
        let mut first = record(UsageKind::Turn, 100, 10);
        first.request_id = Some("call-a".into());
        let mut second = record(UsageKind::Turn, 200, 20);
        second.request_id = Some("call-b".into());
        append_records(&dir, "chat-1", &[first.clone(), second.clone()]).unwrap();
        // The re-booked copy of the same batch lands raw on disk (a crash
        // cut the booking between the two writes; a retry appended again).
        {
            let path = usage_path(&dir, "chat-1").unwrap();
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            for duplicate in [&first, &second] {
                writeln!(file, "{}", serde_json::to_string(duplicate).unwrap()).unwrap();
            }
        }

        // Four lines on disk, two calls on replay: the first copy stands,
        // the re-booked one drops, and the two real calls keep their own
        // separate sums.
        let raw_lines = std::fs::read_to_string(usage_path(&dir, "chat-1").unwrap())
            .unwrap()
            .lines()
            .skip(1)
            .count();
        assert_eq!(raw_lines, 4, "the ledger holds the raw lines");
        let records = load_records(&dir, "chat-1").unwrap();
        assert_eq!(records.len(), 2, "{records:?}");
        assert_eq!(
            records
                .iter()
                .map(|record| record.request_id.as_deref())
                .collect::<Vec<_>>(),
            vec![Some("call-a"), Some("call-b")],
            "the first copy of each call stands"
        );
        let totals = warm_totals(&dir, "chat-1");
        assert_eq!(totals.gross, 110 + 220, "{totals:?}");
        assert_eq!(totals.records, 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    // The fixture-driven shapes below run real task turns through the
    // driver, so the booking path under test is the settle path itself.

    const ROOT: &str = "chat-1";
    const ASK_1: &str = "Where is the search box placement decided?";
    const ASK_2: &str = "And what did the sidebar discussion conclude?";
    const WARM: &str = "warm the chat cwd";

    fn task_seed(source: holt_proto::TaskSource) -> holt_proto::TaskSeed {
        holt_proto::TaskSeed {
            title: "Pinyin search".into(),
            source,
            source_revision: 0,
            created_by: holt_proto::TaskCreator::User,
            access: holt_proto::TaskAccess::Investigation,
            managed: false,
            objective: "Find where the search box placement is decided".into(),
            criteria: vec![],
            depends_on: vec![],
        }
    }

    /// One ordinary Turn parks the project directory on the root chat —
    /// the cwd a task turn follows (the driver slice's warm_chat shape).
    async fn warm_chat(engine: &crate::LocalEngine, fixture: &Fixture) {
        let RpcReply::Stream(mut events) = engine
            .handle(methods::WATCH_TURN_TERMINAL_EVENTS, serde_json::json!({}))
            .await
            .unwrap()
        else {
            panic!("WatchTurnTerminalEvents did not return a stream");
        };
        crate::test_rpc::run_prompt(engine, ROOT, &fixture.cwd(), WARM).await;
        let frame = crate::test_rpc::next_frame(&mut events).await;
        assert_eq!(frame["outcome"], "succeeded", "{frame}");
    }

    fn task_attribution(records: &[UsageRecord]) -> Vec<&UsageRecord> {
        records
            .iter()
            .filter(|record| record.task_id.is_some())
            .collect()
    }

    /// Wait until the task's driver has finished `count` dequeued requests
    /// (the subscribe_turns watch, read fresh so an already-settled turn
    /// never waits).
    async fn wait_progress(
        table: &std::sync::Arc<crate::orchestration::driver::TaskRunTable>,
        task_id: &str,
        count: u32,
    ) {
        let mut progress = table.subscribe_turns(task_id).unwrap();
        while *progress.borrow() < count {
            tokio::time::timeout(std::time::Duration::from_secs(10), progress.changed())
                .await
                .expect("timed out waiting for the driver's progress")
                .expect("the driver dropped the progress watch");
        }
    }

    /// Send one task turn through the driver with the model pieces resolved
    /// the way the RPC slice will resolve them.
    async fn send_turn(
        engine: &crate::LocalEngine,
        table: &std::sync::Arc<crate::orchestration::driver::TaskRunTable>,
        task_id: &str,
        instruction: &str,
    ) {
        let (model, api_key) = engine
            .service
            .providers
            .model_with_key("openai", "openai/gpt-5.4")
            .await;
        table
            .enqueue_turn(
                task_id,
                crate::orchestration::driver::TaskTurnRequest {
                    instruction: instruction.to_string(),
                    background: None,
                    params: crate::orchestration::runtime::TaskRunParams {
                        model: model.unwrap(),
                        api_key: api_key.expect("fixture pins the key"),
                        reasoning: None,
                        search_backend: None,
                        skills: engine.service.skills.clone(),
                    },
                },
            )
            .unwrap();
    }

    /// AC-1, the continuation half: a task continuing a legacy child books
    /// only the calls its own runs made — the child's historical spend
    /// stays in the root ledger as the subagent records it always was,
    /// attributed to nothing else, and the task's reference summary is the
    /// new calls alone.
    #[tokio::test]
    async fn orchestration_usage_a_continuation_books_only_the_calls_its_own_runs_made() {
        use holt_core::ai::types::{JsF64, Usage, UsageCost};

        let fixture = Fixture::new();
        let continuation_usage = Usage {
            input: 210,
            output: 21,
            cache_read: 3,
            cache_write: 4,
            total_tokens: 238,
            cost: UsageCost {
                input: JsF64(0.001),
                ..Default::default()
            },
            ..Default::default()
        };
        let provider = ScriptedProvider::new(vec![ScriptedReply::text("warm answer")])
            .with_chat_script(
                ASK_1,
                vec![ScriptedReply::text_with_usage(
                    "task answer",
                    continuation_usage.clone(),
                )],
            );
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        warm_chat(&engine, &fixture).await;

        // The legacy child's historical spend sits in the root ledger as
        // the pre-task ledger wrote it — a subagent record, attributed to
        // nothing further.
        let mut legacy = record(UsageKind::Subagent, 500, 50);
        legacy.subagent_doc_id = Some("chat-1--sub--doc-1".into());
        append_records(fixture.data_dir.path(), ROOT, &[legacy]).unwrap();
        let baseline = warm_totals(fixture.data_dir.path(), ROOT).gross;

        let doc_id = "chat-1--sub--doc-1";
        let collection = engine.service.runtime.task_collection(ROOT).unwrap();
        let task = collection
            .create_task(
                task_seed(holt_proto::TaskSource::LegacyChild {
                    doc_id: doc_id.into(),
                }),
                b"",
            )
            .unwrap();

        // One real continuation turn through the driver.
        let table = engine.service.runtime.task_driver(ROOT).unwrap();
        send_turn(&engine, &table, &task.task_id, ASK_1).await;
        wait_progress(&table, &task.task_id, 1).await;
        let settled = collection
            .snapshot()
            .tasks
            .into_iter()
            .find(|record| record.task_id == task.task_id)
            .unwrap();
        let run_id = match &settled.outcome {
            Some(holt_proto::TaskOutcome::Completed { run_id }) => run_id.clone(),
            other => panic!("the continuation turn did not complete: {other:?}"),
        };

        // The task's own attribution is the new call alone: one record,
        // the turn's usage, stamped with the task and the run it booked
        // under.
        let records = load_records(fixture.data_dir.path(), ROOT).unwrap();
        let attributed = task_attribution(&records);
        assert_eq!(attributed.len(), 1, "{attributed:?}");
        let booked = attributed[0];
        assert_eq!(booked.kind, UsageKind::Turn);
        assert_eq!(booked.task_id.as_deref(), Some(task.task_id.as_str()));
        assert_eq!(booked.run_id.as_deref(), Some(run_id.as_str()));
        assert_eq!(
            (
                booked.input,
                booked.output,
                booked.cache_read,
                booked.cache_write
            ),
            (210, 21, 3, 4),
            "{booked:?}"
        );

        // The legacy spend never moved into the task: it replays as the
        // subagent record it always was — untouched, attributed to nothing.
        let untouched = records
            .iter()
            .find(|candidate| candidate.kind == UsageKind::Subagent)
            .expect("the legacy subagent record survives");
        assert_eq!(untouched.subagent_doc_id.as_deref(), Some(doc_id));
        assert_eq!(untouched.task_id, None, "{untouched:?}");
        assert_eq!(untouched.run_id, None, "{untouched:?}");
        assert_eq!((untouched.input, untouched.output), (500, 50));

        // The task's reference summary reads the root ledger by stamp and
        // sums to the new call alone — the root's own increment carries
        // exactly the same numbers.
        let by_task = task_usage_totals(fixture.data_dir.path(), ROOT);
        assert_eq!(by_task.len(), 1, "{by_task:?}");
        assert_eq!(by_task[&task.task_id].gross, 210 + 21 + 3 + 4);
        assert_eq!(
            by_task[&task.task_id].records, 1,
            "one real call, one record"
        );
        assert_eq!(
            warm_totals(fixture.data_dir.path(), ROOT).gross - baseline,
            210 + 21 + 3 + 4,
            "the root ledger grew by exactly the continuation's own call"
        );
    }

    /// AC-1, the consistency half: two tasks running under one root
    /// summarize to exactly the root ledger's increment — each task's
    /// reference total is its own calls, and the map's gross sums to the
    /// delta the root ledger grew by.
    #[tokio::test]
    async fn orchestration_usage_two_tasks_sums_match_the_root_ledgers_increment() {
        use holt_core::ai::types::Usage;

        let fixture = Fixture::new();
        let first_usage = Usage {
            input: 210,
            output: 21,
            total_tokens: 231,
            ..Default::default()
        };
        let second_usage = Usage {
            input: 77,
            output: 7,
            total_tokens: 84,
            ..Default::default()
        };
        let provider = ScriptedProvider::new(vec![ScriptedReply::text("warm answer")])
            .with_chat_script(
                ASK_1,
                vec![ScriptedReply::text_with_usage(
                    "first answer",
                    first_usage.clone(),
                )],
            )
            .with_chat_script(
                ASK_2,
                vec![ScriptedReply::text_with_usage(
                    "second answer",
                    second_usage.clone(),
                )],
            );
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        warm_chat(&engine, &fixture).await;
        let baseline = warm_totals(fixture.data_dir.path(), ROOT).gross;

        let collection = engine.service.runtime.task_collection(ROOT).unwrap();
        let first = collection
            .create_task(task_seed(holt_proto::TaskSource::Root), b"")
            .unwrap();
        let second = collection
            .create_task(task_seed(holt_proto::TaskSource::Root), b"")
            .unwrap();
        let table = engine.service.runtime.task_driver(ROOT).unwrap();
        send_turn(&engine, &table, &first.task_id, ASK_1).await;
        send_turn(&engine, &table, &second.task_id, ASK_2).await;
        wait_progress(&table, &first.task_id, 1).await;
        wait_progress(&table, &second.task_id, 1).await;

        let by_task = task_usage_totals(fixture.data_dir.path(), ROOT);
        assert_eq!(by_task.len(), 2, "{by_task:?}");
        assert_eq!(by_task[&first.task_id].gross, 210 + 21);
        assert_eq!(by_task[&second.task_id].gross, 77 + 7);
        let increment = warm_totals(fixture.data_dir.path(), ROOT).gross - baseline;
        assert_eq!(
            by_task.values().map(|totals| totals.gross).sum::<u64>(),
            increment,
            "the per-task reference sums and the root ledger's increment agree"
        );

        // Each task's records ride the run id its own settle committed —
        // the two runs are distinct and never cross.
        let records = load_records(fixture.data_dir.path(), ROOT).unwrap();
        let snapshot = collection.snapshot();
        for (task, usage) in [(&first, &first_usage), (&second, &second_usage)] {
            let run_id = snapshot
                .tasks
                .iter()
                .find(|record| record.task_id == task.task_id)
                .and_then(|record| record.outcome.clone())
                .map(|outcome| match outcome {
                    holt_proto::TaskOutcome::Completed { run_id } => run_id,
                    other => panic!("unexpected outcome: {other:?}"),
                })
                .expect("the task completed");
            let booked: Vec<&UsageRecord> = records
                .iter()
                .filter(|record| record.task_id.as_deref() == Some(task.task_id.as_str()))
                .collect();
            assert_eq!(booked.len(), 1, "{booked:?}");
            assert_eq!(booked[0].run_id.as_deref(), Some(run_id.as_str()));
            assert_eq!(booked[0].input, usage.input);
            assert_eq!(booked[0].output, usage.output);
        }
    }

    /// AC-2: re-booking the calls a settle already booked — the replay a
    /// restart between the ledger append and the record commit produces —
    /// bills them once, and a genuinely new call books separately on its
    /// own id.
    #[tokio::test]
    async fn orchestration_usage_a_rebook_of_the_same_calls_bills_once_and_a_new_call_separately() {
        use holt_core::ai::types::Usage;

        let fixture = Fixture::new();
        let first_usage = Usage {
            input: 210,
            output: 21,
            total_tokens: 231,
            ..Default::default()
        };
        let second_usage = Usage {
            input: 55,
            output: 5,
            total_tokens: 60,
            ..Default::default()
        };
        let provider = ScriptedProvider::new(vec![ScriptedReply::text("warm answer")])
            .with_chat_script(
                ASK_1,
                vec![ScriptedReply::text_with_usage("first answer", first_usage)],
            )
            .with_chat_script(
                ASK_2,
                vec![ScriptedReply::text_with_usage(
                    "second answer",
                    second_usage,
                )],
            );
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        warm_chat(&engine, &fixture).await;
        let collection = engine.service.runtime.task_collection(ROOT).unwrap();
        let task = collection
            .create_task(task_seed(holt_proto::TaskSource::Root), b"")
            .unwrap();
        let table = engine.service.runtime.task_driver(ROOT).unwrap();

        send_turn(&engine, &table, &task.task_id, ASK_1).await;
        wait_progress(&table, &task.task_id, 1).await;

        // The first turn's call is booked and stamped; take the batch as
        // the settle produced it.
        let booked: Vec<UsageRecord> = load_records(fixture.data_dir.path(), ROOT)
            .unwrap()
            .into_iter()
            .filter(|record| record.task_id.is_some())
            .collect();
        assert_eq!(booked.len(), 1, "{booked:?}");
        let first_request_id = booked[0].request_id.clone().expect("the call's id");
        let before = warm_totals(fixture.data_dir.path(), ROOT);

        // The restart between the append and the record commit: whatever
        // replays the settled batch — this process retrying the booking,
        // or a recovery slice re-booking a drained outcome — bills each
        // call once. The numbers on the root chat do not move.
        crate::usage::book_task_usage(
            &engine.service.runtime,
            ROOT,
            &task.task_id,
            booked[0].run_id.as_deref(),
            booked.clone(),
        );
        let replayed = warm_totals(fixture.data_dir.path(), ROOT);
        assert_eq!(replayed.gross, before.gross, "the re-book changed nothing");
        assert_eq!(replayed.records, before.records, "{before:?}");
        let raw_lines = std::fs::read_to_string(
            fixture
                .data_dir
                .path()
                .join("usage")
                .join(format!("{ROOT}.jsonl")),
        )
        .unwrap()
        .lines()
        .skip(1)
        .count() as u64;
        assert_eq!(
            raw_lines, before.records,
            "no duplicate line joined the ledger"
        );

        // A genuinely new call — the second turn the executor really ran —
        // books on its own id, metered separately from the first.
        send_turn(&engine, &table, &task.task_id, ASK_2).await;
        wait_progress(&table, &task.task_id, 2).await;
        let records = load_records(fixture.data_dir.path(), ROOT).unwrap();
        let attributed = task_attribution(&records);
        assert_eq!(attributed.len(), 2, "{attributed:?}");
        let second_request_id = attributed[1].request_id.clone().expect("the call's id");
        assert_ne!(
            first_request_id, second_request_id,
            "two real calls never share a request id"
        );
        assert_eq!(attributed[1].input, 55);
        let after = warm_totals(fixture.data_dir.path(), ROOT);
        assert_eq!(after.gross - before.gross, 55 + 5);
        assert_eq!(after.records, before.records + 1);
        let by_task = task_usage_totals(fixture.data_dir.path(), ROOT);
        assert_eq!(
            by_task[&task.task_id].gross,
            210 + 21 + 55 + 5,
            "{by_task:?}"
        );
    }

    /// A booking that arrives after the root chat was deleted drops the
    /// batch and leaves nothing behind: no ledger file resurrects behind
    /// the delete, and no runtime for the deleted root joins the runtime
    /// cache — the booking resolves the root through `live_chat`, whose
    /// registry check sits inside the cache lock, so a delete that raced
    /// past its retain cannot have a runtime re-inserted for it.
    #[tokio::test]
    async fn orchestration_usage_a_booking_for_a_deleted_root_drops_the_batch_and_leaves_no_runtime()
     {
        let fixture = Fixture::new();
        let provider = ScriptedProvider::new(vec![]);
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;

        // The delete completes its whole flow before the booking lands:
        // its remove_chat has already evicted the cached runtime, so the
        // booking is exactly the reviewer's ghost shape — a get-or-insert
        // arriving after the eviction.
        engine
            .handle(
                methods::MUTATE,
                serde_json::json!({"op": "deleteChat", "chatId": ROOT}),
            )
            .await
            .unwrap();
        assert!(
            engine.service.runtime.loaded_chat(ROOT).is_none(),
            "the delete left the runtime cached"
        );

        let mut phantom = record(UsageKind::Turn, 210, 21);
        phantom.request_id = Some("call-phantom".into());
        crate::usage::book_task_usage(
            &engine.service.runtime,
            ROOT,
            "task-phantom",
            None,
            vec![phantom],
        );

        // No ledger file resurrects behind the delete, and no runtime for
        // the deleted root joined the cache.
        assert!(
            !fixture
                .data_dir
                .path()
                .join("usage")
                .join(format!("{ROOT}.jsonl"))
                .exists(),
            "a booking after the delete wrote a ledger file"
        );
        assert!(
            engine.service.runtime.loaded_chat(ROOT).is_none(),
            "the booking left a runtime for a deleted root in the cache"
        );
        // The registry-aware resolver agrees with the cache's emptiness.
        assert!(engine.service.runtime.live_chat(ROOT).is_none());
    }

    #[tokio::test]
    async fn orchestration_usage_dedupes_duplicate_request_ids_within_one_batch() {
        let fixture = Fixture::new();
        let provider = ScriptedProvider::new(vec![]);
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;

        let mut first = record(UsageKind::Turn, 100, 10);
        first.request_id = Some("dup-req-1".into());
        let mut duplicate = record(UsageKind::Turn, 200, 20);
        duplicate.request_id = Some("dup-req-1".into());
        crate::usage::book_task_usage(
            &engine.service.runtime,
            ROOT,
            "task-1",
            Some("run-1"),
            vec![first, duplicate],
        );
        let stored = load_records(fixture.data_dir.path(), ROOT).unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].input, 100);
        assert_eq!(stored[0].output, 10);
    }
}
