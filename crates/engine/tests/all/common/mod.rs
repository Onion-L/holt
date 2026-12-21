//! Shared fixtures for the scripted-provider test seam: a fake model
//! transport injected through `EngineConfig::stream_fn` so RPC-handle tests
//! drive a full Turn without a real provider. The provider records the
//! message list of every request it receives and replies from a script —
//! text, tool calls, an aborted stream, a provider error, a hanging
//! stream — with fixed usage numbers so token-dependent behavior stays
//! deterministic.
//!
//! The `Fixture` and watch helpers around it assemble a real engine on
//! temp dirs and drive it through `RpcService::handle` exactly as the UI
//! does. Every later History/Compaction test rides this seam; no
//! production code path depends on it.

#![allow(dead_code)] // not every test target uses every helper

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::StreamExt;
use holt_core::agent::types::StreamFn;
use holt_core::ai::types::{
    AssistantContent, AssistantMessage, AssistantMessageEvent, BlockContent, Context, DoneReason,
    ErrorReason, Message, Model, StopReason, TextContent, ToolCall, Usage,
};
use holt_engine::{EngineConfig, LocalEngine};
use holt_rpc::{RpcReply, RpcService, methods};
use tempfile::TempDir;

/// The pump timeout. Headroom, not a load budget: the 10 s this replaced
/// failed on a state race (a wait that could never see its frame), and the
/// fix was to read the watch's current value — see `wait_for_chat_status`
/// and the 2026-10-23 RETROS entry. Keep it generous; widen it only after
/// proving the frame actually arrives.
const WAIT: Duration = Duration::from_secs(30);

// ---------------------------------------------------------------------------
// The scripted provider
// ---------------------------------------------------------------------------

/// One scripted model reply — what the "provider" answers the next request
/// it receives.
pub enum ScriptedReply {
    /// A finished text reply.
    Text(String),
    /// A finished reply with no content block at all and stop reason
    /// `stop` — the degenerate "the model said nothing" shape.
    Empty,
    /// A finished reply whose only block is an empty text block — the
    /// shape issue #21's provider actually returned.
    EmptyText,
    /// A finished text reply reporting different usage than the provider
    /// pin (compaction tests anchor the estimator on exactly one reply).
    TextWithUsage { text: String, usage: Usage },
    /// Tool calls: the loop executes them against the chat's working
    /// directory and asks the model again, so the script needs a following
    /// entry for the second round.
    ToolCalls(Vec<ToolCall>),
    /// Tool calls reporting different usage than the provider pin (the
    /// mid-Turn compaction fires off a tool round's own usage).
    ToolCallsWithUsage { calls: Vec<ToolCall>, usage: Usage },
    /// A stream cut mid-text — the shape an interruption leaves behind: the
    /// partial content and any tool calls already streamed land, stop
    /// reason `aborted`, and the calls never execute.
    Aborted {
        partial: String,
        tool_calls: Vec<ToolCall>,
    },
    /// A provider failure: the error string rides the assistant message,
    /// stop reason `error`.
    Failed(String),
    /// A stream that never terminates — the "engine killed mid-Turn"
    /// stand-in: nothing arrives and the Turn hangs, so the test can drop
    /// the engine with the run in flight.
    Silent,
    /// A transport that observes cancellation but delays its terminal event.
    Cancelling {
        observed: Arc<tokio::sync::Notify>,
        finish: Arc<tokio::sync::Notify>,
    },
    /// A text reply held back until the test releases the gate — the
    /// deterministic "resolve AFTER some other RPC has landed" primitive
    /// (rename/delete racing a Title-task result).
    Gated {
        gate: Arc<tokio::sync::Notify>,
        text: String,
    },
}

impl ScriptedReply {
    pub fn text(text: impl Into<String>) -> Self {
        ScriptedReply::Text(text.into())
    }

    pub fn text_with_usage(text: impl Into<String>, usage: Usage) -> Self {
        ScriptedReply::TextWithUsage {
            text: text.into(),
            usage,
        }
    }

    /// A single tool call with the given id, name, and JSON arguments.
    pub fn tool_call(id: &str, name: &str, arguments: serde_json::Value) -> Self {
        ScriptedReply::ToolCalls(vec![tool_call(id, name, arguments)])
    }

    /// An interruption with only partial text on the wire.
    pub fn aborted(partial: impl Into<String>) -> Self {
        ScriptedReply::Aborted {
            partial: partial.into(),
            tool_calls: Vec::new(),
        }
    }

    /// A text reply that lands only once `gate.notify_one()` fires.
    pub fn gated(gate: Arc<tokio::sync::Notify>, text: impl Into<String>) -> Self {
        ScriptedReply::Gated {
            gate,
            text: text.into(),
        }
    }

    /// A single tool-call round with a usage pin (see `ToolCallsWithUsage`).
    pub fn tool_call_with_usage(
        id: &str,
        name: &str,
        arguments: serde_json::Value,
        usage: Usage,
    ) -> Self {
        ScriptedReply::ToolCallsWithUsage {
            calls: vec![tool_call(id, name, arguments)],
            usage,
        }
    }

    /// An interruption that cut the stream after tool calls had streamed
    /// but before they could run.
    pub fn aborted_with_tool_calls(partial: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        ScriptedReply::Aborted {
            partial: partial.into(),
            tool_calls,
        }
    }
}

/// A holt-core `ToolCall` with the fields the engine's tools read (the rest
/// default).
pub fn tool_call(id: &str, name: &str, arguments: serde_json::Value) -> ToolCall {
    ToolCall {
        id: id.to_string(),
        name: name.to_string(),
        arguments: arguments.as_object().cloned().unwrap_or_default(),
        ..Default::default()
    }
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default()
}

/// The full Title-task system prompt for the built-in instruction: the
/// engine's fixed framing with the default style notes embedded. Tests
/// route and identify Title-task requests by this exact string.
pub fn default_title_system_prompt() -> String {
    holt_engine::title_system_prompt(holt_proto::DEFAULT_TITLE_INSTRUCTION)
}

/// A per-reply rewrite with the request it answers in hand — for a reply
/// whose arguments embed something only the engine knows once the request
/// exists (an entry id stated in the system prompt).
type ReplyHook = Arc<dyn Fn(&RecordedRequest, &mut ScriptedReply) + Send + Sync>;

/// A scripted provider: records the message list of every request, replies
/// from a queue of [`ScriptedReply`]s. The usage reported by every reply is
/// fixed at construction so compaction thresholds in tests are
/// deterministic.
pub struct ScriptedProvider {
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    script: Arc<Mutex<VecDeque<ScriptedReply>>>,
    /// Replies reserved for Title-task requests (identified by their system
    /// prompt), so a turn's multi-round script never interleaves with title
    /// replies.
    title: Option<TitleScript>,
    /// Per-chat reply queues (plan 007): one shared sequential script cannot
    /// serve two chats running at once — whichever chat requests next would
    /// draw the other chat's reply, and a Turn scripted to answer with a tool
    /// call never reaches its gate. Routed by the request's trailing user
    /// message (the prompt), which rides every request of that chat's Turn.
    chats: Arc<Mutex<HashMap<String, VecDeque<ScriptedReply>>>>,
    paused_reply: Option<(usize, Arc<tokio::sync::Notify>)>,
    usage: Usage,
    reply_hook: Option<ReplyHook>,
}

#[derive(Clone)]
struct TitleScript {
    instruction: String,
    replies: Arc<Mutex<VecDeque<ScriptedReply>>>,
}

/// The usage every scripted reply reports by default — small, fixed, and
/// distinct in each field so a leaked real usage would stand out.
pub fn fixed_usage() -> Usage {
    Usage {
        input: 111,
        output: 11,
        cache_read: 0,
        cache_write: 0,
        total_tokens: 122,
        ..Default::default()
    }
}

impl ScriptedProvider {
    pub fn new(script: Vec<ScriptedReply>) -> Self {
        Self {
            requests: Arc::new(Mutex::new(Vec::new())),
            script: Arc::new(Mutex::new(script.into())),
            title: None,
            chats: Arc::new(Mutex::new(HashMap::new())),
            paused_reply: None,
            usage: fixed_usage(),
            reply_hook: None,
        }
    }

    /// Rewrite every reply just before it is streamed, with the request it
    /// answers. Runs after the reply was drawn from its queue, so it can
    /// fill in what the queue could not know.
    pub fn with_reply_hook(
        mut self,
        hook: impl Fn(&RecordedRequest, &mut ScriptedReply) + Send + Sync + 'static,
    ) -> Self {
        self.reply_hook = Some(Arc::new(hook));
        self
    }

    /// Reserve a reply queue for one chat, keyed by the prompt that opens
    /// its Turn (the request's trailing user message — the loop replays the
    /// whole history, so the prompt routes every round of that Turn). Chats
    /// running at once must draw from their own sequences; the shared
    /// Appends to the shared script — the two-Turn pattern where a later
    /// round's arguments embed an id only the earlier round can produce
    /// (model_proposal → model_apply).
    pub fn push(&self, reply: ScriptedReply) {
        self.script
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(reply);
    }

    /// `script` stays the fallback for single-chat tests.
    pub fn with_chat_script(self, prompt: &str, replies: Vec<ScriptedReply>) -> Self {
        self.chats
            .lock()
            .unwrap()
            .insert(prompt.to_string(), replies.into());
        self
    }

    /// Pause one zero-based provider reply until the returned notifier is
    /// triggered. The request is recorded and its context snapshot published
    /// before the reply waits, so tests can observe a lossy watch frame
    /// without letting a tool round supersede it.
    pub fn with_paused_reply(mut self, index: usize) -> (Self, Arc<tokio::sync::Notify>) {
        let resume = Arc::new(tokio::sync::Notify::new());
        self.paused_reply = Some((index, Arc::clone(&resume)));
        (self, resume)
    }

    /// Route Title-task requests — the ones whose system prompt is exactly
    /// `system_prompt` (the engine's fixed framing; see
    /// [`default_title_system_prompt`]) — to their own reply queue.
    pub fn with_title_script(mut self, system_prompt: &str, replies: Vec<ScriptedReply>) -> Self {
        self.title = Some(TitleScript {
            instruction: system_prompt.to_string(),
            replies: Arc::new(Mutex::new(replies.into())),
        });
        self
    }

    /// Pin the usage every reply reports (the knob compaction tests turn to
    /// cross the threshold deterministically).
    pub fn with_usage(mut self, usage: Usage) -> Self {
        self.usage = usage;
        self
    }

    /// The transport to inject through `EngineConfig::stream_fn`.
    pub fn stream_fn(&self) -> StreamFn {
        let requests = Arc::clone(&self.requests);
        let script = Arc::clone(&self.script);
        let title = self.title.clone();
        let chats = Arc::clone(&self.chats);
        let paused_reply = self.paused_reply.clone();
        let usage = self.usage.clone();
        let reply_hook = self.reply_hook.clone();
        Arc::new(move |model: &Model, context: &Context, options| {
            let mut recorded_requests = requests.lock().unwrap();
            recorded_requests.push(RecordedRequest {
                model: model.id.clone(),
                core_model: model.clone(),
                reasoning: options
                    .and_then(|options| options.reasoning)
                    .map(|reasoning| format!("{reasoning:?}")),
                messages: context.messages.clone(),
                system_prompt: context.system_prompt.clone(),
                tools: context.tools.as_ref().map_or(0, Vec::len),
                tool_names: context
                    .tools
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .map(|tool| tool.name.clone())
                    .collect(),
                tool_descriptions: context
                    .tools
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .map(|tool| tool.description.clone())
                    .collect(),
                tool_parameters: context
                    .tools
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .map(|tool| tool.parameters.clone())
                    .collect(),
            });
            let request_index = recorded_requests.len() - 1;
            drop(recorded_requests);
            let reply = match &title {
                Some(title)
                    if context.system_prompt.as_deref() == Some(title.instruction.as_str()) =>
                {
                    title.replies.lock().unwrap().pop_front()
                }
                _ => {
                    // The trailing user message is the Turn's prompt (the
                    // loop replays history, so it rides every round); a
                    // chat-registered prompt draws from that chat's queue.
                    let prompt = context
                        .messages
                        .iter()
                        .rev()
                        .find_map(|message| match message {
                            Message::User(user) => Some(user.content.text()),
                            _ => None,
                        });
                    let mut chats = chats.lock().unwrap();
                    prompt
                        .as_deref()
                        .and_then(|prompt| chats.get_mut(prompt))
                        .and_then(|queue| queue.pop_front())
                        .or_else(|| script.lock().unwrap().pop_front())
                }
            }
            .unwrap_or_else(|| {
                ScriptedReply::Failed("scripted provider ran out of replies".into())
            });
            let mut reply = reply;
            if let Some(hook) = &reply_hook {
                let request = requests.lock().unwrap()[request_index].clone();
                hook(&request, &mut reply);
            }
            let stream =
                holt_core::ai::utils::event_stream::create_assistant_message_event_stream();
            if let Some((_, resume)) = paused_reply
                .as_ref()
                .filter(|(index, _)| *index == request_index)
            {
                let reply_stream = stream.clone();
                let model = model.clone();
                let usage = usage.clone();
                let cancel = options.and_then(|options| options.base.base.signal.clone());
                let resume = Arc::clone(resume);
                tokio::spawn(async move {
                    resume.notified().await;
                    push_reply(&reply_stream, reply, &model, &usage, cancel);
                });
            } else {
                push_reply(
                    &stream,
                    reply,
                    model,
                    &usage,
                    options.and_then(|options| options.base.base.signal.clone()),
                );
            }
            Ok(stream)
        })
    }

    /// Each request in arrival order — what the model would receive, plus
    /// the system prompt and tool count it was served with.
    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }

    /// Replace a queued scripted text reply before it is consumed, for a
    /// response that needs an id produced by the engine during the test.
    pub fn replace_text(&self, previous: &str, replacement: &str) {
        let mut script = self.script.lock().unwrap();
        for reply in script.iter_mut() {
            let ScriptedReply::Text(text) = reply else {
                continue;
            };
            if text == previous {
                *text = replacement.to_owned();
                return;
            }
        }
        panic!("scripted text reply {previous:?} was not found");
    }

    /// Replace one queued scripted tool call after the engine has supplied
    /// runtime-derived fixture data such as its Workspace locator.
    pub fn replace_tool_arguments(&self, id: &str, arguments: serde_json::Value) {
        let arguments = arguments.as_object().cloned().unwrap_or_default();
        let mut script = self.script.lock().unwrap();
        for reply in script.iter_mut() {
            let calls = match reply {
                ScriptedReply::ToolCalls(calls)
                | ScriptedReply::ToolCallsWithUsage { calls, .. } => calls,
                _ => continue,
            };
            if let Some(call) = calls.iter_mut().find(|call| call.id == id) {
                call.arguments = arguments;
                return;
            }
        }
        panic!("scripted tool call {id:?} was not found");
    }
}

/// One recorded provider request.
#[derive(Clone)]
pub struct RecordedRequest {
    pub model: String,
    pub core_model: Model,
    pub reasoning: Option<String>,
    pub messages: Vec<Message>,
    pub system_prompt: Option<String>,
    /// How many tools the request advertised (0 = a bare completion).
    pub tools: usize,
    pub tool_names: Vec<String>,
    /// Each advertised tool's description, aligned with `tool_names` —
    /// the seam that proves server-side text reached the model verbatim
    /// (or capped, for the MCP ceilings).
    pub tool_descriptions: Vec<String>,
    /// Each advertised tool's parameter schema, aligned with `tool_names`.
    pub tool_parameters: Vec<serde_json::Value>,
}

/// Render one scripted reply onto a fresh stream as its terminal event —
/// the same event shape the real transports terminate with, so the loop's
/// finalize path sees an authentic message.
fn push_reply(
    stream: &holt_core::ai::utils::event_stream::AssistantMessageEventStream,
    reply: ScriptedReply,
    model: &Model,
    usage: &Usage,
    cancel: Option<tokio_util::sync::CancellationToken>,
) {
    let mut message = AssistantMessage {
        api: model.api.clone(),
        provider: model.provider.clone(),
        model: model.id.clone(),
        usage: usage.clone(),
        timestamp: now_millis(),
        ..Default::default()
    };
    match reply {
        ScriptedReply::Empty | ScriptedReply::EmptyText => {
            if matches!(reply, ScriptedReply::EmptyText) {
                message.content = vec![AssistantContent::Text(TextContent {
                    text: String::new(),
                    ..Default::default()
                })];
            }
            message.stop_reason = StopReason::Stop;
            stream.push(AssistantMessageEvent::Done {
                reason: DoneReason::Stop,
                message,
            });
        }
        ScriptedReply::Text(text) => {
            message.content = vec![AssistantContent::Text(TextContent {
                text,
                ..Default::default()
            })];
            message.stop_reason = StopReason::Stop;
            stream.push(AssistantMessageEvent::Done {
                reason: DoneReason::Stop,
                message,
            });
        }
        ScriptedReply::TextWithUsage { text, usage } => {
            message.usage = usage;
            message.content = vec![AssistantContent::Text(TextContent {
                text,
                ..Default::default()
            })];
            message.stop_reason = StopReason::Stop;
            stream.push(AssistantMessageEvent::Done {
                reason: DoneReason::Stop,
                message,
            });
        }
        ScriptedReply::ToolCalls(calls) => {
            message.content = calls.into_iter().map(AssistantContent::ToolCall).collect();
            message.stop_reason = StopReason::ToolUse;
            stream.push(AssistantMessageEvent::Done {
                reason: DoneReason::ToolUse,
                message,
            });
        }
        ScriptedReply::ToolCallsWithUsage { calls, usage } => {
            message.usage = usage;
            message.content = calls.into_iter().map(AssistantContent::ToolCall).collect();
            message.stop_reason = StopReason::ToolUse;
            stream.push(AssistantMessageEvent::Done {
                reason: DoneReason::ToolUse,
                message,
            });
        }
        ScriptedReply::Aborted {
            partial,
            tool_calls,
        } => {
            // The half-streamed shape: a start with the partial content,
            // then the abort terminal carrying the same content — mirroring
            // the real transports' aborted message (stop reason `aborted`,
            // "Request was aborted" as its error message).
            let mut content = vec![AssistantContent::Text(TextContent {
                text: partial,
                ..Default::default()
            })];
            content.extend(tool_calls.into_iter().map(AssistantContent::ToolCall));
            message.content = content;
            message.stop_reason = StopReason::Aborted;
            message.error_message = Some("Request was aborted".into());
            stream.push(AssistantMessageEvent::Start {
                partial: message.clone(),
            });
            stream.push(AssistantMessageEvent::Error {
                reason: ErrorReason::Aborted,
                error: message,
            });
        }
        ScriptedReply::Failed(error) => {
            message.stop_reason = StopReason::Error;
            message.error_message = Some(error);
            stream.push(AssistantMessageEvent::Error {
                reason: ErrorReason::Error,
                error: message,
            });
        }
        // Nothing is pushed: `next` never resolves, the Turn never ends.
        ScriptedReply::Silent => {}
        ScriptedReply::Cancelling { observed, finish } => {
            message.content = vec![AssistantContent::Text(TextContent {
                text: "partial A".into(),
                ..Default::default()
            })];
            stream.push(AssistantMessageEvent::Start {
                partial: message.clone(),
            });
            let stream = stream.clone();
            tokio::spawn(async move {
                cancel
                    .expect("transport cancellation token")
                    .cancelled()
                    .await;
                observed.notify_one();
                finish.notified().await;
                message.stop_reason = StopReason::Aborted;
                message.error_message = Some("Request was aborted".into());
                stream.push(AssistantMessageEvent::Error {
                    reason: ErrorReason::Aborted,
                    error: message,
                });
            });
        }
        ScriptedReply::Gated { gate, text } => {
            // Push the terminal event only after the test releases the gate.
            let stream = stream.clone();
            let usage = usage.clone();
            let (api, provider, model_id) =
                (model.api.clone(), model.provider.clone(), model.id.clone());
            tokio::spawn(async move {
                gate.notified().await;
                let mut message = AssistantMessage {
                    api,
                    provider,
                    model: model_id,
                    usage,
                    timestamp: now_millis(),
                    ..Default::default()
                };
                message.content = vec![AssistantContent::Text(TextContent {
                    text,
                    ..Default::default()
                })];
                message.stop_reason = StopReason::Stop;
                stream.push(AssistantMessageEvent::Done {
                    reason: DoneReason::Stop,
                    message,
                });
            });
        }
    }
}

// ---------------------------------------------------------------------------
// The engine fixture and RPC-driving helpers
// ---------------------------------------------------------------------------

pub struct Fixture {
    /// The chat's working directory.
    pub project_dir: TempDir,
    /// The personal skill root override — pinned empty so the system prompt
    /// stays fixture-driven, not machine-driven.
    pub personal_dir: TempDir,
    pub data_dir: TempDir,
}

impl Fixture {
    pub fn new() -> Self {
        Self {
            project_dir: TempDir::new().unwrap(),
            personal_dir: TempDir::new().unwrap(),
            data_dir: TempDir::new().unwrap(),
        }
    }

    pub fn engine(&self, provider: &ScriptedProvider) -> LocalEngine {
        LocalEngine::assemble(&EngineConfig {
            data_dir: self.data_dir.path().to_path_buf(),
            personal_skills_dir: Some(self.personal_dir.path().to_path_buf()),
            stream_fn: Some(provider.stream_fn()),
            search_backend_resolver: None,
            clock: None,
            exec_shell: None,
        })
        .unwrap()
    }

    /// The scripted engine plus an injected search-backend resolver
    /// (ADR-web-tools-full-text-ungated-pluggable-search): the injected table stands in for the built-in one when
    /// the engine resolves the configured backend at Turn admission.
    pub fn engine_with_search_backend(
        &self,
        provider: &ScriptedProvider,
        resolver: holt_engine::SearchBackendResolver,
    ) -> LocalEngine {
        LocalEngine::assemble(&EngineConfig {
            data_dir: self.data_dir.path().to_path_buf(),
            personal_skills_dir: Some(self.personal_dir.path().to_path_buf()),
            stream_fn: Some(provider.stream_fn()),
            search_backend_resolver: Some(resolver),
            clock: None,
            exec_shell: None,
        })
        .unwrap()
    }

    /// The scripted engine on a manual clock the test advances.
    pub fn engine_with_clock(
        &self,
        provider: &ScriptedProvider,
        clock: holt_engine::Clock,
    ) -> LocalEngine {
        LocalEngine::assemble(&EngineConfig {
            data_dir: self.data_dir.path().to_path_buf(),
            personal_skills_dir: Some(self.personal_dir.path().to_path_buf()),
            stream_fn: Some(provider.stream_fn()),
            search_backend_resolver: None,
            clock: Some(clock),
            exec_shell: None,
        })
        .unwrap()
    }

    pub fn cwd(&self) -> String {
        self.project_dir.path().display().to_string()
    }
}

/// One frame off a watch, with a timeout so a silent engine fails the test
/// instead of hanging it.
pub async fn next_frame<S>(stream: &mut S) -> serde_json::Value
where
    S: StreamExt<Item = serde_json::Value> + Unpin,
{
    tokio::time::timeout(WAIT, stream.next())
        .await
        .expect("timed out waiting for a watch frame")
        .expect("watch stream ended")
}

/// Configure the provider key and create the chat the runs target.
pub async fn setup_chat(engine: &LocalEngine, chat_id: &str) {
    setup_chat_with(engine, chat_id, true).await;
}

/// [`setup_chat`] without the test model pinned, for the suites that test the
/// catalog layers themselves: a live record sits above the overlay, so a
/// pinned model would mask the overlay entry under test.
pub async fn setup_chat_unpinned(engine: &LocalEngine, chat_id: &str) {
    setup_chat_with(engine, chat_id, false).await;
}

async fn setup_chat_with(engine: &LocalEngine, chat_id: &str, pin_model: bool) {
    engine
        .handle(
            methods::SAVE_PROVIDER_KEY,
            serde_json::json!({ "providerId": "openai", "key": "not-a-real-key" }),
        )
        .await
        .unwrap();
    if pin_model {
        pin_test_model(engine, true).await;
    }
    engine
        .handle(
            methods::MUTATE,
            serde_json::json!({ "op": "createChat", "chatId": chat_id }),
        )
        .await
        .unwrap();
}

/// The model the runs target, with its context window pinned to the 272K the
/// compaction, usage and overflow suites are written against: the compiled
/// catalog's figure for `gpt-5.4` follows models.dev (1,050K since the
/// 2026-11 refresh), and a record replaces the catalog entry outright. The
/// rest of the record is the catalog's own shape.
pub async fn pin_test_model(engine: &LocalEngine, deferred: bool) {
    engine
        .handle(
            methods::SAVE_MODEL_RECORD,
            serde_json::json!({
                "providerId": "openai",
                "record": {
                    "id": "gpt-5.4",
                    "name": "GPT-5.4",
                    "api": "openai-responses",
                    "provider": "openai",
                    "baseUrl": "https://api.openai.com/v1",
                    "reasoning": true,
                    "thinkingLevelMap": {
                        "off": "none",
                        "minimal": null,
                        "low": "low",
                        "medium": "medium",
                        "high": "high",
                        "xhigh": "xhigh",
                        "max": null
                    },
                    "input": ["text", "image"],
                    "cost": {
                        "input": 2.5,
                        "output": 15,
                        "cacheRead": 0.25,
                        "cacheWrite": 0,
                        "tiers": [
                            {
                                "inputTokensAbove": 272_000,
                                "input": 5,
                                "output": 22.5,
                                "cacheRead": 0.5,
                                "cacheWrite": 0
                            }
                        ]
                    },
                    "compat": {
                        "supportsStrictMode": true,
                        "supportsOpenAIGrammarTools": true,
                        "supportsAdditionalTools": deferred,
                        "supportsToolSearch": deferred
                    },
                    "contextWindow": 272_000,
                    "maxTokens": 128_000
                }
            }),
        )
        .await
        .unwrap();
}

/// The stored permission mode of a chat row, read through the WatchChats
/// surface (the frames the UI's mode chip renders).
pub async fn watched_permission_mode(engine: &LocalEngine, chat_id: &str) -> serde_json::Value {
    let RpcReply::Stream(mut chats) = engine
        .handle(methods::WATCH_CHATS, serde_json::json!({}))
        .await
        .unwrap()
    else {
        panic!("WatchChats did not return a stream");
    };
    let frame = next_frame(&mut chats).await;
    frame
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == chat_id)
        .unwrap_or_else(|| panic!("chat {chat_id} missing from the watch"))
        .pointer("/config/permissionMode")
        .cloned()
        .expect("the chat carries a config with a permission mode")
}

/// `setup_chat` plus a full-access switch — for tests whose scripted Turns
/// run mutating tools (bash/write/edit) while testing something other than
/// the permission gate (ADR-permission-modes-gate-mutations-no-os-sandbox): a confirm-changes chat would pause
/// those calls behind an approval nothing resolves.
pub async fn setup_ungated_chat(engine: &LocalEngine, chat_id: &str) {
    setup_chat(engine, chat_id).await;
    engine
        .handle(
            methods::MUTATE,
            serde_json::json!({
                "op": "setChatPermissionMode",
                "chatId": chat_id,
                "mode": "full-access",
            }),
        )
        .await
        .unwrap();
}

/// Queue a run command exactly as the composer serializes it.
pub async fn run_prompt(engine: &LocalEngine, chat_id: &str, cwd: &str, prompt: &str) {
    let payload = serde_json::json!({
        "chatId": chat_id,
        "command": {
            "kind": "run",
            "messageId": message_id(prompt),
            "request": {
                "prompt": prompt,
                "provider": "openai",
                "model": "openai/gpt-5.4",
                "reasoning": null,
                "modelOptions": {},
                "cwd": cwd,
                "sandbox": "workspace-write"
            }
        }
    });
    assert!(
        payload["command"]["request"]
            .get("workflowRequested")
            .is_none(),
        "ordinary run_prompt must never set workflowRequested"
    );
    let parsed: holt_proto::RunRequest =
        serde_json::from_value(payload["command"]["request"].clone()).unwrap();
    assert!(!parsed.workflow_requested);
    engine
        .handle(methods::QUEUE_COMMAND, payload)
        .await
        .unwrap();
}

/// Wait for this prompt's durable completion. An idle session snapshot can
/// still belong to the previous Turn, and a timeline follow-up has its own id.
pub async fn run_prompt_to_completion(
    engine: &LocalEngine,
    chat_id: &str,
    cwd: &str,
    prompt: &str,
) {
    let RpcReply::Stream(mut events) = engine
        .handle(methods::WATCH_TURN_TERMINAL_EVENTS, serde_json::json!({}))
        .await
        .unwrap()
    else {
        panic!("WatchTurnTerminalEvents did not return a stream");
    };
    let id = message_id(prompt);
    run_prompt(engine, chat_id, cwd, prompt).await;
    loop {
        let event = next_frame(&mut events).await;
        if event["chatId"] == chat_id && event["messageId"] == id {
            assert_eq!(event["outcome"], "succeeded", "{prompt}: {event}");
            return;
        }
    }
}

/// Queue an explicit `/workflow <task>` command, keeping the message id bound
/// to the raw `task` so existing rewind/transcript assertions stay aligned.
pub async fn run_workflow_prompt(engine: &LocalEngine, chat_id: &str, cwd: &str, task: &str) {
    let prompt = format!("{task}\n\n{}", holt_proto::WORKFLOW_BLOCK_HEADER);
    engine
        .handle(
            methods::QUEUE_COMMAND,
            serde_json::json!({
                "chatId": chat_id,
                "command": {
                    "kind": "run",
                    "messageId": message_id(task),
                    "request": {
                        "prompt": prompt,
                        "provider": "openai",
                        "model": "openai/gpt-5.4",
                        "reasoning": null,
                        "modelOptions": {},
                        "cwd": cwd,
                        "sandbox": "workspace-write",
                        "workflowRequested": true
                    }
                }
            }),
        )
        .await
        .unwrap();
}

/// Read the started request's Workflow authorization from the durable queue.
pub fn started_workflow_requested(data_dir: &std::path::Path, chat_id: &str) -> bool {
    let bytes = std::fs::read(data_dir.join("queues").join(format!("{chat_id}.json")))
        .expect("read queue file");
    let record: serde_json::Value = serde_json::from_slice(&bytes).expect("parse queue json");
    record["started"]["message"]["request"]["workflowRequested"]
        .as_bool()
        .unwrap_or(false)
}

/// A filesystem-safe stand-in for a message id (prompt text is not).
fn uuid_tag(text: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in text.bytes() {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("m{hash:x}")
}

/// The transcript user-message id `run_prompt` queues `prompt` under —
/// the id a rewind to that message addresses.
pub fn message_id(prompt: &str) -> String {
    format!("message-{}", uuid_tag(prompt))
}

/// Pump session frames until `chat_id` carries `status`. For a transition
/// the caller knows is still ahead — [`subscribe`] already consumed the
/// opening snapshot. A state that may ALREADY hold (a Turn that settled
/// before this point, a restart's resumed Turn) needs
/// [`wait_for_chat_status`]: no change would ever wake a frame pump again.
pub async fn wait_for_session_status<S>(sessions: &mut S, chat_id: &str, status: &str)
where
    S: StreamExt<Item = serde_json::Value> + Unpin,
{
    loop {
        let frame = next_frame(sessions).await;
        if session_frame_reports(&frame, chat_id, status) {
            return;
        }
    }
}

/// Wait until `chat_id` carries `status`, current value first: every
/// subscription opens with the watch's present snapshot, so a state reached
/// before this call counts. The subscription is opened here, never upstream,
/// which is what makes the wait immune to the ordering it starts from.
pub async fn wait_for_chat_status(engine: &LocalEngine, chat_id: &str, status: &str) {
    let RpcReply::Stream(mut sessions) = engine
        .handle(methods::WATCH_SESSIONS, serde_json::json!({}))
        .await
        .unwrap()
    else {
        panic!("WatchSessions did not return a stream");
    };
    loop {
        let frame = next_frame(&mut sessions).await;
        if session_frame_reports(&frame, chat_id, status) {
            return;
        }
    }
}

fn session_frame_reports(frame: &serde_json::Value, chat_id: &str, status: &str) -> bool {
    frame.as_array().is_some_and(|rows| {
        rows.iter()
            .any(|row| row["chatId"] == chat_id && row["status"] == status)
    })
}

/// Pump transcript frames until some entry or append carries `needle` (a
/// text or error part, or a streaming append). [`subscribe`] already
/// consumed the whole-history opening reset, so text that landed before
/// this point is gone: use [`wait_for_transcript`] for that.
pub async fn wait_for_transcript_text<S>(transcript: &mut S, needle: &str)
where
    S: StreamExt<Item = serde_json::Value> + Unpin,
{
    loop {
        let frame = next_frame(transcript).await;
        if frame.to_string().contains(needle) {
            return;
        }
    }
}

/// Wait until the transcript carries `needle`, current value first: the
/// subscription opens with the whole-history `reset`, so text that landed
/// before this call counts — the restart-shaped wait, where the reply may
/// have arrived while nothing was watching.
pub async fn wait_for_transcript(engine: &LocalEngine, chat_id: &str, needle: &str) {
    let RpcReply::Stream(mut transcript) = engine
        .handle(
            methods::WATCH_DOC_MESSAGES,
            serde_json::json!({ "chatId": chat_id }),
        )
        .await
        .unwrap()
    else {
        panic!("WatchDocMessages did not return a stream");
    };
    loop {
        let frame = next_frame(&mut transcript).await;
        if frame.to_string().contains(needle) {
            return;
        }
    }
}

/// Poll the scripted provider until it has received `count` requests.
pub async fn wait_for_requests(provider: &ScriptedProvider, count: usize) {
    let deadline = std::time::Instant::now() + WAIT;
    while provider.requests().len() < count {
        if std::time::Instant::now() > deadline {
            panic!(
                "provider never received {count} requests (saw {})",
                provider.requests().len()
            );
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Subscribe both watches and drain their opening frames (the transcript's
/// whole-history `reset` — empty for a fresh chat, the persisted history
/// after a restart — and the sessions snapshot) so the first frame after a
/// queued command is signal, not noise.
pub async fn subscribe(
    engine: &LocalEngine,
    chat_id: &str,
) -> (
    impl StreamExt<Item = serde_json::Value> + Unpin + use<>,
    impl StreamExt<Item = serde_json::Value> + Unpin + use<>,
) {
    let RpcReply::Stream(mut transcript) = engine
        .handle(
            methods::WATCH_DOC_MESSAGES,
            serde_json::json!({ "chatId": chat_id }),
        )
        .await
        .unwrap()
    else {
        panic!("WatchDocMessages did not return a stream");
    };
    let _ = transcript.next().await.expect("transcript watch ended");
    let RpcReply::Stream(mut sessions) = engine
        .handle(methods::WATCH_SESSIONS, serde_json::json!({}))
        .await
        .unwrap()
    else {
        panic!("WatchSessions did not return a stream");
    };
    let _ = sessions.next().await.expect("sessions watch ended");
    (transcript, sessions)
}

/// The tool-call ids a transcript snapshot carries, read off its `tool`
/// parts — the structural spelling of "the transcript shows call X", which
/// an id inside another field (a device id, a message id) can never spoof.
pub fn transcript_tool_ids(snapshot: &serde_json::Value) -> Vec<String> {
    snapshot["reset"]
        .as_array()
        .unwrap_or(&vec![])
        .iter()
        .flat_map(|entry| entry["parts"].as_array().cloned().unwrap_or_default())
        .filter(|part| part["kind"] == "tool")
        .filter_map(|part| part["id"].as_str().map(str::to_owned))
        .collect()
}

/// The transcript watch's opening frame — the whole-history `reset` a
/// freshly opened chat replays (restored rows, notices and all).
pub async fn transcript_snapshot(engine: &LocalEngine, chat_id: &str) -> serde_json::Value {
    let RpcReply::Stream(mut transcript) = engine
        .handle(
            methods::WATCH_DOC_MESSAGES,
            serde_json::json!({ "chatId": chat_id }),
        )
        .await
        .unwrap()
    else {
        panic!("WatchDocMessages did not return a stream");
    };
    transcript.next().await.expect("transcript watch ended")
}

// ---------------------------------------------------------------------------
// Permission-gate helpers (ADR-permission-modes-gate-mutations-no-os-sandbox): polling over the transcript watch.
// A verdict's settle stamp lands shortly AFTER the resolve RPC replies, so
// polling keys on the tool-call id, never on "any pending gate".
// ---------------------------------------------------------------------------

/// Wait until `tool_call_id`'s chip gate is in `want` state ("pending",
/// "settled:allowed", …), returning its approval id.
pub async fn wait_for_gate(
    engine: &LocalEngine,
    chat_id: &str,
    tool_call_id: &str,
    want: &str,
) -> String {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let snapshot = transcript_snapshot(engine, chat_id).await;
        for entry in snapshot["reset"].as_array().unwrap_or(&vec![]) {
            for part in entry["parts"].as_array().unwrap_or(&vec![]) {
                let gate = &part["gate"];
                if part["id"] == tool_call_id && !gate.is_null() {
                    let state = match gate["state"]["kind"].as_str() {
                        Some("settled") => format!(
                            "settled:{}",
                            gate["state"]["verdict"]["kind"].as_str().unwrap_or("?")
                        ),
                        Some(kind) => kind.to_string(),
                        None => String::new(),
                    };
                    if state == want {
                        return gate["id"].as_str().unwrap().to_string();
                    }
                }
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "gate {tool_call_id} never reached {want}; transcript: {snapshot}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Format a gate JSON value as the comparable state string.
pub fn gate_state_raw(gate: &serde_json::Value) -> String {
    match gate["state"]["kind"].as_str() {
        Some("settled") => format!(
            "settled:{}",
            gate["state"]["verdict"]["kind"].as_str().unwrap_or("?")
        ),
        Some(kind) => kind.to_string(),
        None => String::new(),
    }
}

/// The gate state a chip carries ("none" when the part has no gate).
pub async fn gate_state(engine: &LocalEngine, chat_id: &str, tool_call_id: &str) -> String {
    let snapshot = transcript_snapshot(engine, chat_id).await;
    for entry in snapshot["reset"].as_array().unwrap_or(&vec![]) {
        for part in entry["parts"].as_array().unwrap_or(&vec![]) {
            if part["id"] == tool_call_id {
                let gate = &part["gate"];
                if gate.is_null() {
                    return "none".into();
                }
                return match gate["state"]["kind"].as_str() {
                    Some("settled") => format!(
                        "settled:{}",
                        gate["state"]["verdict"]["kind"].as_str().unwrap_or("?")
                    ),
                    Some(kind) => kind.to_string(),
                    None => String::new(),
                };
            }
        }
    }
    panic!("tool {tool_call_id} not in transcript")
}

/// Submit one verdict on a pending approval.
pub async fn resolve_approval(engine: &LocalEngine, approval_id: &str, verdict: serde_json::Value) {
    engine
        .handle(
            methods::RESOLVE_APPROVAL,
            serde_json::json!({ "approvalId": approval_id, "verdict": verdict }),
        )
        .await
        .unwrap();
}

// ---------------------------------------------------------------------------
// Request-message summaries — the assertion vocabulary for "what the model
// would receive"
// ---------------------------------------------------------------------------

/// Render one request's message list as comparable strings:
/// `user:<text>`, `assistant:<text>`, `assistant:toolcall:<id>`,
/// `toolresult:<id>:<text>`.
pub fn summarize(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .map(|message| match message {
            Message::User(user) => format!("user:{}", user.content.text()),
            Message::Assistant(assistant) => {
                let mut parts: Vec<String> = assistant
                    .content
                    .iter()
                    .map(|block| match block {
                        AssistantContent::Text(text) => format!("text:{}", text.text),
                        AssistantContent::ToolCall(call) => format!("toolcall:{}", call.id),
                        AssistantContent::Thinking(_) => "thinking".to_string(),
                    })
                    .collect();
                if let Some(error) = &assistant.error_message {
                    parts.push(format!("error:{error}"));
                }
                format!("assistant:{}", parts.join("+"))
            }
            Message::ToolResult(result) => {
                let text: Vec<String> = result
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        BlockContent::Text(text) => Some(text.text.clone()),
                        _ => None,
                    })
                    .collect();
                format!("toolresult:{}:{}", result.tool_call_id, text.join("|"))
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Session-worktree fixtures (ADR-session-worktrees-are-chat-owned-isolation),
// shared by the worktree suite and the orchestration suites that open a
// task on a worktree chat.
// ---------------------------------------------------------------------------

/// A minimal repo: `main` with README.md, and a `feature` branch whose tip
/// adds feature.txt — so creation-base and branch-reuse semantics have
/// distinguishable tips while the main working tree stays clean.
pub fn setup_worktree_repo(dir: &std::path::Path) {
    use std::path::Path;

    let repo = init_repo(dir);
    repo.set_head("refs/heads/main").unwrap();
    let sig = git2::Signature::now("t", "t@t").unwrap();
    let mut index = repo.index().unwrap();
    std::fs::write(dir.join("README.md"), "hello\n").unwrap();
    index.add_path(Path::new("README.md")).unwrap();
    index.write().unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    repo.commit(Some("refs/heads/main"), &sig, &sig, "initial", &tree, &[])
        .unwrap();
    let parent = repo
        .find_commit(repo.refname_to_id("refs/heads/main").unwrap())
        .unwrap();
    std::fs::write(dir.join("feature.txt"), "feature work\n").unwrap();
    let mut index = repo.index().unwrap();
    index.add_path(Path::new("feature.txt")).unwrap();
    index.write().unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    repo.commit(
        Some("refs/heads/feature"),
        &sig,
        &sig,
        "feature",
        &tree,
        &[&parent],
    )
    .unwrap();
    // The commit never touches the working tree: drop the leftover so the
    // main checkout stays byte-clean for the isolation assertions.
    std::fs::remove_file(dir.join("feature.txt")).unwrap();
}

/// createChat with the isolation intent pre-stamped (the UI's shape), then
/// full access so the scripted write tool executes instead of parking.
pub async fn create_worktree_chat(
    engine: &LocalEngine,
    chat_id: &str,
    repo_path: &str,
    base: &str,
) {
    engine
        .handle(
            methods::SAVE_PROVIDER_KEY,
            serde_json::json!({ "providerId": "openai", "key": "not-a-real-key" }),
        )
        .await
        .unwrap();
    engine
        .handle(
            methods::MUTATE,
            serde_json::json!({
                "op": "createChat",
                "chatId": chat_id,
                "cwd": repo_path,
                "worktree": { "repoPath": repo_path, "base": base },
                "config": {
                    "provider": "openai",
                    "model": "openai/gpt-5.4",
                    "reasoning": null,
                },
            }),
        )
        .await
        .unwrap();
    engine
        .handle(
            methods::MUTATE,
            serde_json::json!({
                "op": "setChatPermissionMode",
                "chatId": chat_id,
                "mode": "full-access",
            }),
        )
        .await
        .unwrap();
}

// ---------------------------------------------------------------------------
// Orchestration task helpers (dynamic-orchestration §3.8): the unary
// calls, the two watches, and the collection-frame reads every task RPC
// suite drives. Real RPC exactly as the UI issues it.
// ---------------------------------------------------------------------------

/// One unary call, the reply value unwrapped.
pub async fn call_value(
    engine: &LocalEngine,
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value, holt_rpc::RpcError> {
    match engine.handle(method, params).await? {
        RpcReply::Value(value) => Ok(value),
        RpcReply::Stream(_) => panic!("{method} returned a stream where a reply was expected"),
    }
}

/// `CreateChatTask` with a root source (a side chat opened from the main
/// chat) — the first message under `request_id`.
pub async fn create_root_task(
    engine: &LocalEngine,
    chat: &str,
    request_id: &str,
    message: &str,
) -> Result<serde_json::Value, holt_rpc::RpcError> {
    call_value(
        engine,
        methods::CREATE_CHAT_TASK,
        serde_json::json!({
            "chatId": chat,
            "requestId": request_id,
            "source": {"kind": "root"},
            "message": message,
            "provider": "openai",
            "model": "openai/gpt-5.4"
        }),
    )
    .await
}

/// One `CommandChatTask` call — the action's tagged fields ride flat
/// beside `chatId`/`requestId`, the shape the request flattens.
pub async fn task_command(
    engine: &LocalEngine,
    chat: &str,
    request_id: &str,
    action: serde_json::Value,
) -> Result<serde_json::Value, holt_rpc::RpcError> {
    let mut params = serde_json::json!({"chatId": chat, "requestId": request_id});
    if let serde_json::Value::Object(action) = action {
        params.as_object_mut().unwrap().extend(action);
    }
    call_value(engine, methods::COMMAND_CHAT_TASK, params).await
}

/// Open a `WatchChatTasks` stream for `chat`.
pub async fn watch_tasks(
    engine: &LocalEngine,
    chat: &str,
) -> impl StreamExt<Item = serde_json::Value> + Unpin {
    let RpcReply::Stream(stream) = engine
        .handle(
            methods::WATCH_CHAT_TASKS,
            serde_json::json!({ "chatId": chat }),
        )
        .await
        .unwrap()
    else {
        panic!("WatchChatTasks did not return a stream");
    };
    stream
}

/// Open a `WatchTaskMessages` stream for one task.
pub async fn watch_task_messages(
    engine: &LocalEngine,
    chat: &str,
    task_id: &str,
) -> impl StreamExt<Item = serde_json::Value> + Unpin {
    let RpcReply::Stream(stream) = engine
        .handle(
            methods::WATCH_TASK_MESSAGES,
            serde_json::json!({ "chatId": chat, "taskId": task_id }),
        )
        .await
        .unwrap()
    else {
        panic!("WatchTaskMessages did not return a stream");
    };
    stream
}

/// The collection's committed frame, opened read-only beside the engine's
/// writer — the assertions' view of the task records.
pub fn task_collection(
    data_dir: &std::path::Path,
    chat: &str,
) -> holt_engine::orchestration::store::CollectionSnapshot {
    holt_engine::orchestration::store::TaskCollection::open(data_dir, chat)
        .unwrap()
        .snapshot()
}

/// Poll the collection until one task's record satisfies `ready` — the
/// committed frame is the publish counter, so this replaces fixed delays.
pub async fn wait_task<F>(
    data_dir: &std::path::Path,
    chat: &str,
    task_id: &str,
    ready: F,
) -> holt_proto::ChatTask
where
    F: Fn(&holt_proto::ChatTask) -> bool,
{
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        let task = task_collection(data_dir, chat)
            .tasks
            .into_iter()
            .find(|task| task.task_id == task_id);
        if let Some(task) = task.filter(|task| ready(task)) {
            return task;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "task {task_id} never reached the awaited state: {:?}",
            task_collection(data_dir, chat).tasks
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Wait until the task's phase is `phase` (the wire name, e.g. "idle").
pub async fn wait_task_phase(
    data_dir: &std::path::Path,
    chat: &str,
    task_id: &str,
    phase: &str,
) -> holt_proto::ChatTask {
    wait_task(data_dir, chat, task_id, |task| {
        serde_json::to_value(task.phase)
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            == Some(phase.to_owned())
    })
    .await
}

// ---------------------------------------------------------------------------
// The in-process loopback HTTP server (whole-Turn web-tool tests)
// ---------------------------------------------------------------------------

/// A loopback HTTP/1.1 server answering every request with one fixed
/// response, so a whole Turn's `web_fetch` reaches a page without touching
/// the real network. The engine's own `tools::test_http` is `cfg(test)`
/// and invisible to integration binaries; this is its integration-side
/// twin, trimmed to the one response shape these tests need.
pub struct LoopbackServer {
    /// `http://127.0.0.1:<port>` — the base a scripted call's URL builds on.
    pub base: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for LoopbackServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub async fn serve_loopback(content_type: &'static str, body: &'static [u8]) -> LoopbackServer {
    serve_loopback_with_capture(content_type, body).await.0
}

/// The loopback server answering with a chosen HTTP status — the 401/404
/// seam for probe tests.
pub async fn serve_loopback_status(
    status: u16,
    content_type: &'static str,
    body: &'static [u8],
) -> LoopbackServer {
    serve_loopback_status_with_capture(status, content_type, body)
        .await
        .0
}

/// The loopback server plus every request head it received — the seam that
/// proves what actually left the process (the probe's Authorization header).
pub async fn serve_loopback_with_capture(
    content_type: &'static str,
    body: &'static [u8],
) -> (
    LoopbackServer,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) {
    serve_loopback_status_with_capture(200, content_type, body).await
}

/// The status-parameterized core the loopback helpers delegate to.
pub async fn serve_loopback_status_with_capture(
    status: u16,
    content_type: &'static str,
    body: &'static [u8],
) -> (
    LoopbackServer,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let captured: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let sink = captured.clone();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let sink = sink.clone();
            tokio::spawn(async move {
                // The head is never parsed — draining it is what keeps the
                // client's write from colliding with the response.
                let mut request = [0u8; 2048];
                let mut filled = 0;
                while filled < request.len() {
                    match socket.read(&mut request[filled..]).await {
                        Ok(0) | Err(_) => break,
                        Ok(read) => {
                            filled += read;
                            if request[..filled].windows(4).any(|head| head == b"\r\n\r\n") {
                                break;
                            }
                        }
                    }
                }
                sink.lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(String::from_utf8_lossy(&request[..filled]).into_owned());
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(body).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    (LoopbackServer { base, task }, captured)
}

// ---------------------------------------------------------------------------
// Platform folds for path-spelled fixtures
// ---------------------------------------------------------------------------

/// A canonicalized path in the addressed vocabulary: verbatim prefix
/// (`\\?\`) unwrapped, separators `/`. A no-op on unix.
pub fn addressed(path: &std::path::Path) -> String {
    let text = path.display().to_string().replace('\\', "/");
    text.strip_prefix("//?/").map(str::to_owned).unwrap_or(text)
}

/// Init a fixture repo with hermetic line-ending config: the host's global
/// `core.autocrlf` (true on many Windows checkouts) would otherwise rewrite
/// every fixture checkout and break byte-exact assertions.
pub fn init_repo(path: &std::path::Path) -> git2::Repository {
    let repo = git2::Repository::init(path).unwrap();
    repo.config()
        .unwrap()
        .set_str("core.autocrlf", "false")
        .unwrap();
    repo
}
