//! External Turn execution (tech-design §3.9): send one prompt to a
//! native session, normalize its `session/update` stream into the
//! shapes Holt's transcript/History can consume, and decide when the
//! Turn is actually finished.
//!
//! Quiescence is the load-bearing rule: a prompt *response* alone does
//! not prove the agent stopped. The Turn is complete only when the
//! prompt resolved, no tool call is still active, and no client-side
//! callback (permission/fs/terminal/elicitation — counted by the
//! handler through [`CallTracker`]) is in flight. Anything else is
//! reported `quiescent: false`, which the checkpoint layer turns into
//! an incomplete external window that rewind must refuse (task 13).
//!
//! Tool ids are re-minted stably (`agy_<sha256(segment ␟ native)[:16]>`)
//! so StepLog's `[A-Za-z0-9_-]+` rule holds, ids survive resume, and
//! two segments can never collide in one transcript. Native thinking
//! rides along marked as foreign: when the chat switches back to the
//! Holt Agent, the existing foreign-thinking cleanup in Holt's History
//! transform strips it rather than replaying private traces (REQ-06).

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use holt_acp::AcpConnection;
use holt_acp::schema::{ContentBlock, SessionId, SessionUpdate, ToolCallStatus, ToolKind};
use holt_proto::ToolDiff;
use sha2::{Digest as _, Sha256};
use tokio_util::sync::CancellationToken;

/// Re-mints a native tool-call id into Holt's id space for one segment.
pub fn stable_tool_id(segment_id: &str, native_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(segment_id.as_bytes());
    hasher.update([0]);
    hasher.update(native_id.as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    format!("agy_{hex}")
}

/// One normalized piece of a native Turn, in wire order.
#[derive(Debug, Clone, PartialEq)]
pub enum NormalizedEvent {
    Text(String),
    /// Native thinking. Foreign to Holt: valid transcript content, but
    /// stripped from History when the Holt Agent next reads it.
    Thinking(String),
    ToolCall {
        stable_id: String,
        native_id: String,
        title: String,
        kind: Option<ToolKind>,
        status: ToolCallStatus,
        diffs: Vec<ToolDiff>,
        terminal_id: Option<String>,
        raw_input: Option<serde_json::Value>,
    },
    ToolUpdate {
        stable_id: String,
        native_id: String,
        title: Option<String>,
        status: Option<ToolCallStatus>,
        diffs: Vec<ToolDiff>,
        terminal_id: Option<String>,
        text_output: Option<String>,
    },
    Plan {
        items: Vec<(String, bool)>,
    },
    /// Context-window occupancy the runtime actually reported; `used`
    /// may exceed `size` mid-turn on some runtimes — carried verbatim.
    Usage {
        used: u64,
        size: u64,
    },
    AvailableCommands {
        names: Vec<String>,
    },
    /// An update kind this build does not interpret. Forwarded, never
    /// fatal: agy evolves faster than the schema pin.
    Unknown {
        kind: String,
    },
}

fn content_text(block: &ContentBlock) -> Option<String> {
    match block {
        ContentBlock::Text(text) => Some(text.text.clone()),
        _ => None,
    }
}

fn tool_diffs(content: &[holt_acp::schema::ToolCallContent]) -> Vec<ToolDiff> {
    content
        .iter()
        .filter_map(|item| match item {
            holt_acp::schema::ToolCallContent::Diff(diff) => Some(ToolDiff {
                path: diff.path.display().to_string(),
                old_text: diff.old_text.clone(),
                new_text: diff.new_text.clone(),
            }),
            _ => None,
        })
        .collect()
}

fn tool_terminal(content: &[holt_acp::schema::ToolCallContent]) -> Option<String> {
    content.iter().find_map(|item| match item {
        holt_acp::schema::ToolCallContent::Terminal(terminal) => {
            Some(terminal.terminal_id.0.to_string())
        }
        _ => None,
    })
}

fn tool_text_output(content: &[holt_acp::schema::ToolCallContent]) -> Option<String> {
    let texts: Vec<String> = content
        .iter()
        .filter_map(|item| match item {
            holt_acp::schema::ToolCallContent::Content(inner) => content_text(&inner.content),
            _ => None,
        })
        .collect();
    (!texts.is_empty()).then(|| texts.join("\n"))
}

/// Normalizes one ACP event for `segment_id`. Unknown update kinds map
/// to [`NormalizedEvent::Unknown`] with the wire tag preserved.
pub fn normalize(event: &holt_acp::AcpEvent, segment_id: &str) -> NormalizedEvent {
    match &event.update {
        SessionUpdate::AgentMessageChunk(chunk) => {
            NormalizedEvent::Text(content_text(&chunk.content).unwrap_or_default())
        }
        SessionUpdate::AgentThoughtChunk(chunk) => {
            NormalizedEvent::Thinking(content_text(&chunk.content).unwrap_or_default())
        }
        SessionUpdate::ToolCall(call) => {
            let native = call.tool_call_id.0.to_string();
            NormalizedEvent::ToolCall {
                stable_id: stable_tool_id(segment_id, &native),
                native_id: native,
                title: call.title.clone(),
                kind: Some(call.kind.clone()),
                status: call.status.clone(),
                diffs: tool_diffs(&call.content),
                terminal_id: tool_terminal(&call.content),
                raw_input: call.raw_input.clone(),
            }
        }
        SessionUpdate::ToolCallUpdate(update) => {
            let native = update.tool_call_id.0.to_string();
            NormalizedEvent::ToolUpdate {
                stable_id: stable_tool_id(segment_id, &native),
                native_id: native,
                title: update.fields.title.clone(),
                status: update.fields.status.clone(),
                diffs: tool_diffs(update.fields.content.as_deref().unwrap_or(&[])),
                terminal_id: tool_terminal(update.fields.content.as_deref().unwrap_or(&[])),
                text_output: tool_text_output(update.fields.content.as_deref().unwrap_or(&[])),
            }
        }
        SessionUpdate::Plan(plan) => NormalizedEvent::Plan {
            items: plan
                .entries
                .iter()
                .map(|e| {
                    (
                        e.content.clone(),
                        e.status == holt_acp::schema::PlanEntryStatus::Completed,
                    )
                })
                .collect(),
        },
        SessionUpdate::UsageUpdate(usage) => NormalizedEvent::Usage {
            used: usage.used,
            size: usage.size,
        },
        SessionUpdate::AvailableCommandsUpdate(commands) => NormalizedEvent::AvailableCommands {
            names: commands
                .available_commands
                .iter()
                .map(|c| c.name.clone())
                .collect(),
        },
        other => NormalizedEvent::Unknown {
            kind: update_kind_name(other),
        },
    }
}

fn update_kind_name(update: &SessionUpdate) -> String {
    // Wire tag names (`sessionUpdate` values), for Unknown forwarding.
    let name = match update {
        SessionUpdate::UserMessageChunk(_) => "user_message_chunk",
        SessionUpdate::PlanUpdate(_) => "plan_update",
        SessionUpdate::PlanRemoved(_) => "plan_removed",
        SessionUpdate::CurrentModeUpdate(_) => "current_mode_update",
        SessionUpdate::ConfigOptionUpdate(_) => "config_option_update",
        SessionUpdate::SessionInfoUpdate(_) => "session_info_update",
        SessionUpdate::Notice(_) => "notice",
        SessionUpdate::CompactionUpdate(_) => "compaction_update",
        SessionUpdate::CompactionSummaryChunk(_) => "compaction_summary_chunk",
        SessionUpdate::SubagentUpdate(_) => "subagent_update",
        SessionUpdate::SessionMessage(_) => "session_message",
        SessionUpdate::SessionMessageChunk(_) => "session_message_chunk",
        _ => "other",
    };
    name.to_string()
}

/// Counts client callbacks in flight and records terminal exit codes,
/// so quiescence and shell-failure detection can see what the event
/// stream alone cannot. The engine's handler (task 14's CallPolicy
/// bridge) increments around every callback it serves.
#[derive(Debug, Default)]
pub struct CallTracker {
    inflight: AtomicUsize,
    terminal_exits: Mutex<BTreeMap<String, Option<i32>>>,
}

impl CallTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn begin(&self) {
        self.inflight.fetch_add(1, Ordering::SeqCst);
    }

    pub fn end(&self) {
        self.inflight.fetch_sub(1, Ordering::SeqCst);
    }

    pub fn inflight(&self) -> usize {
        self.inflight.load(Ordering::SeqCst)
    }

    pub fn record_terminal_exit(&self, terminal_id: &str, code: Option<i32>) {
        if let Ok(mut exits) = self.terminal_exits.lock() {
            exits.insert(terminal_id.to_string(), code);
        }
    }

    pub fn terminal_exit(&self, terminal_id: &str) -> Option<Option<i32>> {
        self.terminal_exits
            .lock()
            .ok()
            .and_then(|exits| exits.get(terminal_id).copied())
    }

    /// Whether any recorded terminal exited non-zero (or by signal).
    pub fn saw_nonzero_exit(&self) -> bool {
        self.terminal_exits
            .lock()
            .map(|exits| exits.values().any(|code| *code != Some(0)))
            .unwrap_or(false)
    }
}

/// RAII guard for [`CallTracker`] counts in handler callbacks.
pub struct CallGuard(Arc<CallTracker>);

impl CallGuard {
    pub fn new(tracker: Arc<CallTracker>) -> Self {
        tracker.begin();
        Self(tracker)
    }
}

impl Drop for CallGuard {
    fn drop(&mut self) {
        self.0.end();
    }
}

/// What the executor delivers, in order. The engine's transcript sink
/// (wired with the session manager in the service) writes these into
/// the chat's Transcript/History; tests record them.
pub trait ExternalSink: Send {
    fn event<'a>(&'a mut self, event: NormalizedEvent) -> holt_acp::BoxFuture<'a, ()>;
}

/// A sink that discards everything — for probes that only need the
/// prompt outcome.
#[derive(Debug, Default)]
pub struct DiscardSink;

impl ExternalSink for DiscardSink {
    fn event<'a>(&'a mut self, _event: NormalizedEvent) -> holt_acp::BoxFuture<'a, ()> {
        Box::pin(async {})
    }
}

/// The settled shape of one external Turn.
#[derive(Debug, Clone, PartialEq)]
pub struct PromptOutcome {
    /// Wire stop reason (`end_turn`, `cancelled`, …) or `"error"`.
    pub stop_reason: String,
    /// The agent provably stopped: prompt resolved, no active tools,
    /// no callbacks in flight. `false` marks the Turn's checkpoint
    /// incomplete for rewind purposes.
    pub quiescent: bool,
    pub cancelled: bool,
    /// A client terminal exited non-zero (or by signal) during the
    /// Turn — surfaced even when the tool status said "completed",
    /// because the terminal's real exit is the truth (REQ-12/task 12).
    pub nonzero_shell_exit: bool,
    pub events_seen: usize,
}

/// How long after the prompt resolves we keep draining for trailing
/// updates before declaring quiescence.
const DRAIN_QUIET: Duration = Duration::from_millis(250);

fn track(normalized: &NormalizedEvent, active_tools: &mut HashSet<String>) {
    match normalized {
        NormalizedEvent::ToolCall {
            stable_id, status, ..
        } => {
            if matches!(status, ToolCallStatus::Completed | ToolCallStatus::Failed) {
                active_tools.remove(stable_id);
            } else {
                active_tools.insert(stable_id.clone());
            }
        }
        NormalizedEvent::ToolUpdate {
            stable_id, status, ..
        } => {
            if matches!(
                status,
                Some(ToolCallStatus::Completed | ToolCallStatus::Failed)
            ) {
                active_tools.remove(stable_id);
            } else if status.is_some() {
                active_tools.insert(stable_id.clone());
            }
        }
        _ => {}
    }
}

/// Sends one prompt and consumes the native session's event stream
/// until the Turn settles or `cancel` fires. Events are normalized
/// and forwarded to `sink` in wire order; the prompt request runs
/// concurrently so callbacks (handled on the connection's dispatch
/// loop) interleave correctly.
pub async fn execute_prompt(
    connection: Arc<AcpConnection>,
    session_id: &SessionId,
    segment_id: &str,
    blocks: Vec<ContentBlock>,
    sink: &mut dyn ExternalSink,
    tracker: &CallTracker,
    cancel: &CancellationToken,
) -> PromptOutcome {
    let prompt_task = {
        let connection = connection.clone();
        let session_id = session_id.clone();
        tokio::spawn(async move { connection.prompt_blocks(&session_id, blocks).await })
    };
    let mut prompt_handle = Some(prompt_task);
    let mut stop_reason: Option<String> = None;
    let mut cancelled = false;
    let mut events_seen = 0usize;
    let mut active_tools: HashSet<String> = HashSet::new();

    loop {
        if stop_reason.is_some() {
            // Prompt resolved: only trailing updates can still arrive.
            // Bound the wait so a chatty-but-done agent cannot hold the
            // Turn open forever — quiescence is judged after the drain.
            match tokio::time::timeout(DRAIN_QUIET, connection.next_event()).await {
                Ok(Some(event)) => {
                    events_seen += 1;
                    let normalized = normalize(&event, segment_id);
                    track(&normalized, &mut active_tools);
                    sink.event(normalized).await;
                    continue;
                }
                _ => break,
            }
        }

        // Poll the prompt, the event stream, and cancellation together:
        // checking prompt completion only after an event arrives would
        // deadlock a Turn whose agent replies with no further updates.
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                cancelled = true;
                let _ = connection.cancel(session_id);
                break;
            }
            result = async {
                match &mut prompt_handle {
                    Some(handle) => handle.await,
                    None => std::future::pending().await,
                }
            } => {
                prompt_handle = None;
                stop_reason = Some(match result {
                    Ok(Ok(response)) => format!("{:?}", response.stop_reason),
                    Ok(Err(error)) => format!("error: {error}"),
                    Err(_) => "error: prompt task died".into(),
                });
            }
            event = connection.next_event() => {
                let Some(event) = event else {
                    // Stream closed: the process died or the
                    // connection ended mid-Turn.
                    let _ = connection.cancel(session_id);
                    break;
                };
                events_seen += 1;
                let normalized = normalize(&event, segment_id);
                track(&normalized, &mut active_tools);
                sink.event(normalized).await;
            }
        }
        if cancelled {
            break;
        }
    }

    if prompt_handle.is_some() && !cancelled {
        // The stream ended before the prompt resolved: collect its
        // verdict for the outcome record.
        if let Ok(result) = prompt_handle.take().expect("checked").await {
            match result {
                Ok(response) => stop_reason = Some(format!("{:?}", response.stop_reason)),
                Err(error) => stop_reason = Some(format!("error: {error}")),
            }
        }
    }
    if cancelled {
        stop_reason = Some("Cancelled".into());
    }

    PromptOutcome {
        stop_reason: stop_reason.unwrap_or_else(|| "error: stream closed".into()),
        quiescent: !cancelled && active_tools.is_empty() && tracker.inflight() == 0,
        cancelled,
        nonzero_shell_exit: tracker.saw_nonzero_exit(),
        events_seen,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use holt_acp::schema::SessionUpdate as SU;

    #[test]
    fn stable_ids_are_segment_scoped_and_well_formed() {
        let a = stable_tool_id("seg-1", "call-9");
        let b = stable_tool_id("seg-1", "call-9");
        let c = stable_tool_id("seg-2", "call-9");
        assert_eq!(a, b, "stable across resume");
        assert_ne!(a, c, "segments never collide");
        assert!(a.starts_with("agy_"));
        assert!(
            a.chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
        );
    }

    #[test]
    fn tracker_counts_and_terminal_exits() {
        let guard = CallGuard::new(Arc::new(CallTracker::new()));
        drop(guard);
        let tracker = Arc::new(CallTracker::new());
        let _g1 = CallGuard::new(tracker.clone());
        let g2 = CallGuard::new(tracker.clone());
        assert_eq!(tracker.inflight(), 2);
        drop(g2);
        assert_eq!(tracker.inflight(), 1);
        tracker.record_terminal_exit("t1", Some(0));
        assert!(!tracker.saw_nonzero_exit());
        tracker.record_terminal_exit("t2", Some(3));
        assert!(tracker.saw_nonzero_exit());
        tracker.record_terminal_exit("t3", None);
        assert_eq!(tracker.terminal_exit("t3"), Some(None));
    }

    fn event(update: SessionUpdate) -> holt_acp::AcpEvent {
        holt_acp::AcpEvent {
            session_id: SessionId::new("s1"),
            update,
        }
    }

    #[test]
    fn normalization_covers_the_wire_shapes() {
        use holt_acp::schema::{
            AvailableCommand, AvailableCommandsUpdate, ContentChunk, TextContent, ToolCall,
            ToolCallUpdate, ToolCallUpdateFields, UsageUpdate,
        };

        let text = normalize(
            &event(SU::AgentMessageChunk(ContentChunk::new(
                ContentBlock::Text(TextContent::new("hello")),
            ))),
            "seg",
        );
        assert_eq!(text, NormalizedEvent::Text("hello".into()));

        let call = ToolCall::new("native-1", "read file")
            .kind(ToolKind::Read)
            .status(ToolCallStatus::InProgress);
        let normalized = normalize(&event(SU::ToolCall(call)), "seg");
        match normalized {
            NormalizedEvent::ToolCall {
                stable_id,
                native_id,
                title,
                kind,
                ..
            } => {
                assert_eq!(native_id, "native-1");
                assert_eq!(stable_id, stable_tool_id("seg", "native-1"));
                assert_eq!(title, "read file");
                assert_eq!(kind, Some(ToolKind::Read));
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }

        let update = ToolCallUpdate::new(
            "native-1",
            ToolCallUpdateFields::new().status(ToolCallStatus::Completed),
        );
        match normalize(&event(SU::ToolCallUpdate(update)), "seg") {
            NormalizedEvent::ToolUpdate { status, .. } => {
                assert_eq!(status, Some(ToolCallStatus::Completed));
            }
            other => panic!("expected ToolUpdate, got {other:?}"),
        }

        let usage = normalize(
            &event(SU::UsageUpdate(UsageUpdate::new(1200, 200_000))),
            "seg",
        );
        assert_eq!(
            usage,
            NormalizedEvent::Usage {
                used: 1200,
                size: 200_000
            }
        );

        let commands = normalize(
            &event(SU::AvailableCommandsUpdate(AvailableCommandsUpdate::new(
                vec![AvailableCommand::new("plan", "")],
            ))),
            "seg",
        );
        assert_eq!(
            commands,
            NormalizedEvent::AvailableCommands {
                names: vec!["plan".into()]
            }
        );
    }
}

#[cfg(test)]
mod fake_execute_tests {
    use super::*;
    use holt_acp::permissions::AcpHandler;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex as StdMutex;
    use tokio::sync::Mutex as TokioMutex;

    struct Handler {
        tracker: Arc<CallTracker>,
        terminals: Arc<holt_acp::terminal::TerminalStore>,
        permissions: Arc<StdMutex<Vec<String>>>,
    }

    impl AcpHandler for Handler {
        fn permission<'a>(
            &'a self,
            request: holt_acp::schema::RequestPermissionRequest,
        ) -> holt_acp::BoxFuture<'a, holt_acp::schema::RequestPermissionResponse> {
            let _guard = CallGuard::new(self.tracker.clone());
            let permissions = self.permissions.clone();
            Box::pin(async move {
                permissions
                    .lock()
                    .unwrap()
                    .push(request.tool_call.fields.title.clone().unwrap_or_default());
                holt_acp::permissions::allow_response(&request, false)
            })
        }
        fn write_text_file<'a>(
            &'a self,
            _request: holt_acp::schema::WriteTextFileRequest,
        ) -> holt_acp::BoxFuture<'a, Result<holt_acp::schema::WriteTextFileResponse, String>>
        {
            Box::pin(async { Err("unused".into()) })
        }
        fn read_text_file<'a>(
            &'a self,
            _request: holt_acp::schema::ReadTextFileRequest,
        ) -> holt_acp::BoxFuture<'a, Result<holt_acp::schema::ReadTextFileResponse, String>>
        {
            Box::pin(async { Err("unused".into()) })
        }
        fn create_terminal<'a>(
            &'a self,
            request: holt_acp::schema::CreateTerminalRequest,
        ) -> holt_acp::BoxFuture<'a, Result<holt_acp::schema::CreateTerminalResponse, String>>
        {
            let store = self.terminals.clone();
            let tracker = self.tracker.clone();
            Box::pin(async move {
                let _guard = CallGuard::new(tracker);
                store.create(request).await
            })
        }
        fn terminal_output<'a>(
            &'a self,
            _request: holt_acp::schema::TerminalOutputRequest,
        ) -> holt_acp::BoxFuture<'a, Result<holt_acp::schema::TerminalOutputResponse, String>>
        {
            Box::pin(async { Err("unused".into()) })
        }
        fn wait_for_terminal_exit<'a>(
            &'a self,
            request: holt_acp::schema::WaitForTerminalExitRequest,
        ) -> holt_acp::BoxFuture<'a, Result<holt_acp::schema::WaitForTerminalExitResponse, String>>
        {
            let store = self.terminals.clone();
            let tracker = self.tracker.clone();
            Box::pin(async move {
                let _guard = CallGuard::new(tracker.clone());
                let response = store.wait_for_exit(&request.terminal_id).await?;
                tracker.record_terminal_exit(
                    request.terminal_id.0.as_ref(),
                    response.exit_status.exit_code.map(|c| c as i32),
                );
                Ok(response)
            })
        }
        fn kill_terminal<'a>(
            &'a self,
            _request: holt_acp::schema::KillTerminalRequest,
        ) -> holt_acp::BoxFuture<'a, Result<holt_acp::schema::KillTerminalResponse, String>>
        {
            Box::pin(async { Err("unused".into()) })
        }
        fn release_terminal<'a>(
            &'a self,
            _request: holt_acp::schema::ReleaseTerminalRequest,
        ) -> holt_acp::BoxFuture<'a, Result<holt_acp::schema::ReleaseTerminalResponse, String>>
        {
            Box::pin(async { Err("unused".into()) })
        }
        fn create_elicitation<'a>(
            &'a self,
            _request: holt_acp::schema::CreateElicitationRequest,
        ) -> holt_acp::BoxFuture<'a, Result<holt_acp::schema::CreateElicitationResponse, String>>
        {
            Box::pin(async { Err("unused".into()) })
        }
    }

    #[derive(Default)]
    struct VecSink {
        events: Arc<TokioMutex<Vec<NormalizedEvent>>>,
    }

    impl ExternalSink for VecSink {
        fn event<'a>(&'a mut self, event: NormalizedEvent) -> holt_acp::BoxFuture<'a, ()> {
            let events = self.events.clone();
            Box::pin(async move {
                events.lock().await.push(event);
            })
        }
    }

    const FAKE: &str = r##"
import json, sys
def send(o):
    sys.stdout.write(json.dumps(o) + "\n"); sys.stdout.flush()
def read():
    line = sys.stdin.readline()
    if not line: sys.exit(0)
    return json.loads(line)
def reply(mid, result):
    send({"jsonrpc":"2.0","id":mid,"result":result})
def update(u):
    send({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-1","update":u}})
while True:
    msg = read()
    m = msg.get("method"); mid = msg.get("id"); params = msg.get("params") or {}
    if m == "initialize":
        reply(mid, {"protocolVersion":1,"agentCapabilities":{"loadSession":True},"authMethods":[],"agentInfo":{"name":"fake","version":"1.5.27"}})
    elif m == "session/new":
        reply(mid, {"sessionId":"sess-1","configOptions":[]})
    elif m == "session/prompt":
        if params.get("_meta", {}).get("hang"):
            update({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"starting"}})
            continue
        update({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"working"}})
        update({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"hmm"}})
        update({"sessionUpdate":"notice","severity":"info","title":"hi"})
        update({"sessionUpdate":"tool_call","toolCallId":"call-1","title":"run tests","kind":"execute","status":"in_progress","rawInput":{"command":"make test"}})
        send({"jsonrpc":"2.0","id":"perm-1","method":"session/request_permission","params":{
            "sessionId":"sess-1",
            "toolCall":{"toolCallId":"call-1","title":"run tests","kind":"execute","status":"in_progress"},
            "options":[{"kind":"allow_once","name":"Once","optionId":"o1"},{"kind":"reject_once","name":"No","optionId":"r1"}]}})
        read()
        send({"jsonrpc":"2.0","id":"term-1","method":"terminal/create","params":{
            "sessionId":"sess-1","command":"sh","args":["-c","exit 3"]}})
        created = read()
        term_id = created["result"]["terminalId"]
        send({"jsonrpc":"2.0","id":"wait-1","method":"terminal/wait_for_exit","params":{
            "sessionId":"sess-1","terminalId":term_id}})
        read()
        update({"sessionUpdate":"tool_call_update","toolCallId":"call-1","status":"completed","content":[{"type":"terminal","terminalId":term_id}]})
        update({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"done"}})
        reply(mid, {"stopReason":"end_turn"})
    elif m == "session/cancel":
        pass
    elif mid is not None:
        reply(mid, {})
"##;

    fn write_fake(dir: &Path) -> PathBuf {
        let script = dir.join("agy");
        std::fs::write(&script, format!("#!/usr/bin/env python3\n{FAKE}")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        script
    }

    async fn connect(dir: &Path, handler: Arc<dyn AcpHandler>) -> Arc<AcpConnection> {
        let connection = AcpConnection::connect(
            holt_acp::ConnectOptions::new(write_fake(dir), dir.to_path_buf())
                .env(std::env::vars().collect())
                .startup_timeout(Duration::from_secs(10)),
            handler,
        )
        .await
        .unwrap();
        let mut connection = connection;
        connection
            .initialize(&holt_acp::InitializeOptions::full_client())
            .await
            .unwrap();
        Arc::new(connection)
    }

    #[tokio::test]
    async fn full_turn_normalizes_and_detects_nonzero_shell() {
        let dir = tempfile::tempdir().unwrap();
        let tracker = Arc::new(CallTracker::new());
        let handler = Arc::new(Handler {
            tracker: tracker.clone(),
            terminals: Arc::new(holt_acp::terminal::TerminalStore::new()),
            permissions: Arc::new(StdMutex::new(Vec::new())),
        });
        let permission_log = handler.permissions.clone();
        let connection = connect(dir.path(), handler).await;
        let session = connection
            .session_new(holt_acp::SessionConfig {
                cwd: dir.path().to_path_buf(),
                ..Default::default()
            })
            .await
            .unwrap();

        let mut sink = VecSink::default();
        let recorded = sink.events.clone();
        let outcome = execute_prompt(
            connection.clone(),
            &session.session_id,
            "seg-1",
            vec![ContentBlock::Text(holt_acp::schema::TextContent::new("go"))],
            &mut sink,
            &tracker,
            &CancellationToken::new(),
        )
        .await;

        assert!(outcome.stop_reason.contains("EndTurn"), "{outcome:?}");
        assert!(outcome.quiescent, "{outcome:?}");
        assert!(
            outcome.nonzero_shell_exit,
            "exit 3 must surface: {outcome:?}"
        );
        assert_eq!(permission_log.lock().unwrap().as_slice(), ["run tests"]);

        let events = recorded.lock().await;
        let kinds: Vec<&str> = events
            .iter()
            .map(|e| match e {
                NormalizedEvent::Text(_) => "text",
                NormalizedEvent::Thinking(_) => "thinking",
                NormalizedEvent::ToolCall { .. } => "tool_call",
                NormalizedEvent::ToolUpdate { .. } => "tool_update",
                NormalizedEvent::Unknown { .. } => "unknown",
                NormalizedEvent::Usage { .. } => "usage",
                NormalizedEvent::Plan { .. } => "plan",
                NormalizedEvent::AvailableCommands { .. } => "commands",
            })
            .collect();
        assert_eq!(
            kinds,
            [
                "text",
                "thinking",
                "unknown",
                "tool_call",
                "tool_update",
                "text"
            ]
        );
        match &events[3] {
            NormalizedEvent::ToolCall {
                stable_id,
                terminal_id,
                ..
            } => {
                assert_eq!(stable_id, &stable_tool_id("seg-1", "call-1"));
                assert_eq!(terminal_id, &None);
            }
            other => panic!("expected tool call, got {other:?}"),
        }
        match &events[4] {
            NormalizedEvent::ToolUpdate {
                terminal_id,
                status,
                ..
            } => {
                assert!(terminal_id.is_some());
                assert_eq!(*status, Some(ToolCallStatus::Completed));
            }
            other => panic!("expected tool update, got {other:?}"),
        }
        connection.shutdown().await;
    }

    #[tokio::test]
    async fn cancel_settles_prompt_as_not_quiescent() {
        let dir = tempfile::tempdir().unwrap();
        let tracker = Arc::new(CallTracker::new());
        let handler = Arc::new(Handler {
            tracker: tracker.clone(),
            terminals: Arc::new(holt_acp::terminal::TerminalStore::new()),
            permissions: Arc::new(StdMutex::new(Vec::new())),
        });
        let connection = connect(dir.path(), handler).await;
        let session = connection
            .session_new(holt_acp::SessionConfig {
                cwd: dir.path().to_path_buf(),
                ..Default::default()
            })
            .await
            .unwrap();
        // A token cancelled before the prompt starts: the executor
        // cancels the native session and reports not-quiescent rather
        // than waiting on a prompt nobody will answer.
        let mut sink = VecSink::default();
        let pre_cancelled = CancellationToken::new();
        pre_cancelled.cancel();
        let outcome = execute_prompt(
            connection.clone(),
            &session.session_id,
            "seg-1",
            vec![ContentBlock::Text(holt_acp::schema::TextContent::new("go"))],
            &mut sink,
            &tracker,
            &pre_cancelled,
        )
        .await;
        assert!(outcome.cancelled, "{outcome:?}");
        assert!(!outcome.quiescent);
        connection.shutdown().await;
    }
}

// ---------------------------------------------------------------------------
// Engine wiring: one external Turn against the live chat (task 12's
// executor, driven from queue dispatch). The sink folds native events
// into the chat's single assistant entry exactly like the Holt loop's
// RunSink (invocation chips first, one entry per Turn), appending
// History as completed rounds land; the handler routes every native
// callback through Holt's gate hook before any side effect.
// ---------------------------------------------------------------------------

use holt_core::agent::types::{AgentContext, AgentMessage, BeforeToolCallContext};
use holt_core::ai::types::{
    AssistantContent, AssistantMessage, BlockContent, TextContent, ThinkingContent,
    ToolCall as CoreToolCall, ToolResultMessage, UserContent, UserMessage,
};
use holt_doc::MessagePart;
use holt_doc::parts::MessageStatus;

use crate::EngineService;
use crate::agent::{AgentRun, ChatRuntime, TurnEnd};
use crate::antigravity::profile;
use crate::external_checkpoints::ExternalTurnWindow;
use holt_acp::permissions::{AcpHandler, allow_response, deny_response};
use holt_acp::schema::{
    CreateTerminalRequest, CreateTerminalResponse, KillTerminalRequest, KillTerminalResponse,
    ReadTextFileRequest, ReadTextFileResponse, ReleaseTerminalRequest, ReleaseTerminalResponse,
    RequestPermissionRequest, RequestPermissionResponse, TerminalOutputRequest,
    TerminalOutputResponse, WaitForTerminalExitRequest, WaitForTerminalExitResponse,
    WriteTextFileRequest, WriteTextFileResponse,
};

/// The native tool name Holt's gate/transcript vocabulary uses for a
/// callback kind — reads stay ungated, mutations meet the same hook the
/// Holt loop's tools do.
fn gate_tool_name(kind: Option<&ToolKind>, title: &str) -> &'static str {
    match kind {
        Some(ToolKind::Read)
        | Some(ToolKind::Search)
        | Some(ToolKind::Fetch)
        | Some(ToolKind::Think) => "read",
        Some(ToolKind::Edit) => "edit",
        Some(ToolKind::Execute) => "bash",
        Some(ToolKind::Delete) | Some(ToolKind::Move) => "bash",
        _ => {
            if title.to_ascii_lowercase().contains("edit")
                || title.to_ascii_lowercase().contains("write")
            {
                "edit"
            } else if title.to_ascii_lowercase().contains("bash")
                || title.to_ascii_lowercase().contains("command")
                || title.to_ascii_lowercase().contains("terminal")
            {
                "bash"
            } else {
                "read"
            }
        }
    }
}

struct EngineCallHandler {
    gate: holt_core::agent::types::BeforeToolCallFn,
    tracker: Arc<CallTracker>,
    terminals: Arc<holt_acp::terminal::TerminalStore>,
    segment_id: Arc<std::sync::Mutex<String>>,
    plan_mode: bool,
    full_access: bool,
    cancel: CancellationToken,
}

impl EngineCallHandler {
    fn stable_id(&self, native_id: &str) -> String {
        let segment = self
            .segment_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        stable_tool_id(&segment, native_id)
    }

    async fn authorize(
        &self,
        tool_name: &str,
        stable_id: &str,
        arguments: serde_json::Value,
    ) -> Result<(), String> {
        if self.plan_mode && crate::gate::is_mutating_tool(tool_name) {
            return Err("plan mode is read-only".into());
        }
        let call = CoreToolCall {
            id: stable_id.to_string(),
            name: tool_name.to_string(),
            arguments: arguments.as_object().cloned().unwrap_or_default(),
            ..Default::default()
        };
        let assistant = AssistantMessage {
            content: vec![AssistantContent::ToolCall(call.clone())],
            ..Default::default()
        };
        let result = (self.gate)(
            BeforeToolCallContext {
                assistant_message: assistant,
                tool_call: call,
                args: Arc::new(std::sync::Mutex::new(arguments)),
                context: AgentContext {
                    system_prompt: String::new(),
                    messages: Vec::new(),
                    tools: None,
                },
            },
            Some(self.cancel.clone()),
        )
        .await;
        match result {
            Some(result) if result.block == Some(true) => Err(result
                .reason
                .unwrap_or_else(|| "denied by the permission gate".into())),
            _ => Ok(()),
        }
    }
}

impl AcpHandler for EngineCallHandler {
    fn permission<'a>(
        &'a self,
        request: RequestPermissionRequest,
    ) -> holt_acp::BoxFuture<'a, RequestPermissionResponse> {
        Box::pin(async move {
            let _guard = CallGuard::new(self.tracker.clone());
            let native_id = request.tool_call.tool_call_id.0.to_string();
            let stable_id = self.stable_id(&native_id);
            let fields = &request.tool_call.fields;
            let tool_name =
                gate_tool_name(fields.kind.as_ref(), fields.title.as_deref().unwrap_or(""));
            let diff_path = fields
                .content
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .find_map(|c| match c {
                    holt_acp::schema::ToolCallContent::Diff(diff) => {
                        Some(diff.path.display().to_string())
                    }
                    _ => None,
                });
            let mut args = serde_json::json!({});
            if let Some(path) = &diff_path {
                args["path"] = serde_json::json!(path);
            }
            if let Some(title) = &fields.title {
                args["title"] = serde_json::json!(title);
            }
            match self.authorize(tool_name, &stable_id, args).await {
                Ok(()) => allow_response(&request, self.full_access),
                Err(_) => deny_response(),
            }
        })
    }

    fn write_text_file<'a>(
        &'a self,
        request: WriteTextFileRequest,
    ) -> holt_acp::BoxFuture<'a, Result<WriteTextFileResponse, String>> {
        Box::pin(async move {
            let _guard = CallGuard::new(self.tracker.clone());
            let stable_id = self.stable_id(&request.session_id.0);
            self.authorize(
                "write",
                &stable_id,
                serde_json::json!({ "path": request.path }),
            )
            .await?;
            holt_acp::fs::write_text_file_atomic(
                std::path::Path::new(&request.path),
                &request.content,
            )?;
            Ok(WriteTextFileResponse::new())
        })
    }

    fn read_text_file<'a>(
        &'a self,
        request: ReadTextFileRequest,
    ) -> holt_acp::BoxFuture<'a, Result<ReadTextFileResponse, String>> {
        Box::pin(async move {
            let _guard = CallGuard::new(self.tracker.clone());
            let content = holt_acp::fs::read_text_file(
                std::path::Path::new(&request.path),
                request.line,
                request.limit,
            )?;
            Ok(ReadTextFileResponse::new(content))
        })
    }

    fn create_terminal<'a>(
        &'a self,
        request: CreateTerminalRequest,
    ) -> holt_acp::BoxFuture<'a, Result<CreateTerminalResponse, String>> {
        Box::pin(async move {
            let _guard = CallGuard::new(self.tracker.clone());
            let command = format!("{} {}", request.command, request.args.join(" "));
            let stable_id = self.stable_id(&request.session_id.0);
            self.authorize(
                "bash",
                &stable_id,
                serde_json::json!({ "command": command }),
            )
            .await?;
            self.terminals.create(request).await
        })
    }

    fn terminal_output<'a>(
        &'a self,
        request: TerminalOutputRequest,
    ) -> holt_acp::BoxFuture<'a, Result<TerminalOutputResponse, String>> {
        Box::pin(async move {
            let _guard = CallGuard::new(self.tracker.clone());
            self.terminals.output(&request.terminal_id).await
        })
    }

    fn wait_for_terminal_exit<'a>(
        &'a self,
        request: WaitForTerminalExitRequest,
    ) -> holt_acp::BoxFuture<'a, Result<WaitForTerminalExitResponse, String>> {
        Box::pin(async move {
            let _guard = CallGuard::new(self.tracker.clone());
            let response = self.terminals.wait_for_exit(&request.terminal_id).await?;
            self.tracker.record_terminal_exit(
                request.terminal_id.0.as_ref(),
                response.exit_status.exit_code.map(|c| c as i32),
            );
            Ok(response)
        })
    }

    fn kill_terminal<'a>(
        &'a self,
        request: KillTerminalRequest,
    ) -> holt_acp::BoxFuture<'a, Result<KillTerminalResponse, String>> {
        Box::pin(async move {
            let _guard = CallGuard::new(self.tracker.clone());
            self.terminals.kill(&request.terminal_id).await
        })
    }

    fn release_terminal<'a>(
        &'a self,
        request: ReleaseTerminalRequest,
    ) -> holt_acp::BoxFuture<'a, Result<ReleaseTerminalResponse, String>> {
        Box::pin(async move {
            let _guard = CallGuard::new(self.tracker.clone());
            self.terminals.release(&request.terminal_id).await
        })
    }

    fn create_elicitation<'a>(
        &'a self,
        _request: holt_acp::schema::CreateElicitationRequest,
    ) -> holt_acp::BoxFuture<'a, Result<holt_acp::schema::CreateElicitationResponse, String>> {
        Box::pin(async { Err("questions are not wired for external Turns yet".into()) })
    }
}

// ---------------------------------------------------------------------------
// Engine wiring (continued): the transcript sink and the Turn driver.
// ---------------------------------------------------------------------------

use std::collections::HashMap;

use holt_proto::ToolCall as DocToolCall;
use holt_proto::{PermissionMode as ProtoPermissionMode, TodoItem};

struct EngineSink {
    chat: Arc<ChatRuntime>,
    device_id: String,
    entry_id: String,
    base_parts: Arc<std::sync::Mutex<Vec<MessagePart>>>,
    current: AssistantMessage,
    cwd: String,
    skill_files: HashMap<String, String>,
    cancel: CancellationToken,
    plan_mode: bool,
    model: String,
    resolved_tools: std::collections::HashMap<String, (bool, Option<String>)>,
    plan_part: Option<MessagePart>,
    tracker: Arc<CallTracker>,
}

impl EngineSink {
    fn record_history(&self, message: AgentMessage) {
        self.chat.append_history(message.clone());
        self.chat
            .history
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .push(message);
    }

    fn patch_resolved(&self, parts: &mut Vec<MessagePart>) {
        for part in parts.iter_mut() {
            if let MessagePart::Tool {
                id,
                resolved,
                is_error,
                output,
                ..
            } = part
                && let Some((err, out)) = self.resolved_tools.get(id)
            {
                *resolved = true;
                *is_error = *err;
                if out.is_some() {
                    *output = out.clone();
                }
            }
        }
        if let Some(plan) = &self.plan_part {
            let plan_id = match plan {
                MessagePart::Tool { id, .. } => id.clone(),
                _ => String::new(),
            };
            if let Some(existing) = parts
                .iter_mut()
                .find(|p| matches!(p, MessagePart::Tool { id, .. } if *id == plan_id))
            {
                *existing = plan.clone();
            } else {
                parts.push(plan.clone());
            }
        }
    }

    fn publish(&self, status: MessageStatus) {
        let mut parts = self
            .base_parts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if !self.current.content.is_empty() {
            parts.extend(crate::decode::assistant_parts(
                &AgentMessage::Assistant(Box::new(self.current.clone())),
                parts.len(),
                &self.cwd,
                &self.skill_files,
                self.cancel.is_cancelled(),
                self.plan_mode,
            ));
        }
        self.patch_resolved(&mut parts);
        crate::decode::update_assistant_entry(
            &self.chat,
            &self.entry_id,
            parts,
            status,
            &self.device_id,
            true,
        );
    }

    fn flush_current(&mut self) {
        if self.current.content.is_empty() {
            return;
        }
        let message = std::mem::take(&mut self.current);
        if let Some(for_history) = crate::history::history_assistant(&message) {
            self.record_history(AgentMessage::Assistant(Box::new(for_history)));
        }
        let new_parts = crate::decode::assistant_parts(
            &AgentMessage::Assistant(Box::new(message)),
            self.base_parts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len(),
            &self.cwd,
            &self.skill_files,
            self.cancel.is_cancelled(),
            self.plan_mode,
        );
        self.base_parts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend(new_parts);
    }

    fn push_text(&mut self, text: &str, thinking: bool) {
        if thinking {
            if let Some(AssistantContent::Thinking(block)) = self.current.content.last_mut() {
                block.thinking.push_str(text);
                return;
            }
            self.current
                .content
                .push(AssistantContent::Thinking(ThinkingContent {
                    thinking: text.to_string(),
                    ..Default::default()
                }));
        } else {
            if let Some(AssistantContent::Text(block)) = self.current.content.last_mut() {
                block.text.push_str(text);
                return;
            }
            self.current
                .content
                .push(AssistantContent::Text(TextContent {
                    text: text.to_string(),
                    ..Default::default()
                }));
        }
    }
}

impl ExternalSink for EngineSink {
    fn event<'a>(&'a mut self, event: NormalizedEvent) -> holt_acp::BoxFuture<'a, ()> {
        Box::pin(async move {
            match event {
                NormalizedEvent::Text(text) => {
                    self.push_text(&text, false);
                    self.publish(MessageStatus::Streaming);
                }
                NormalizedEvent::Thinking(text) => {
                    self.push_text(&text, true);
                    self.publish(MessageStatus::Streaming);
                }
                NormalizedEvent::ToolCall {
                    stable_id,
                    title,
                    kind,
                    raw_input,
                    ..
                } => {
                    let name = gate_tool_name(kind.as_ref(), &title).to_string();
                    self.current
                        .content
                        .push(AssistantContent::ToolCall(CoreToolCall {
                            id: stable_id,
                            name,
                            arguments: raw_input
                                .and_then(|v| v.as_object().cloned())
                                .unwrap_or_default(),
                            ..Default::default()
                        }));
                    self.publish(MessageStatus::Streaming);
                }
                NormalizedEvent::ToolUpdate {
                    stable_id,
                    native_id: _,
                    title,
                    status,
                    text_output,
                    terminal_id,
                    ..
                } => {
                    if matches!(
                        status,
                        Some(ToolCallStatus::Completed | ToolCallStatus::Failed)
                    ) {
                        let mut is_error = matches!(status, Some(ToolCallStatus::Failed));
                        if let Some(term) = &terminal_id
                            && matches!(
                                self.tracker.terminal_exit(term),
                                Some(Some(code)) if code != 0
                            )
                        {
                            is_error = true;
                        }
                        let output = text_output.clone().or_else(|| title.clone()).map(|s| {
                            if s.chars().count() > 2000 {
                                s.chars().take(2000).collect()
                            } else {
                                s
                            }
                        });
                        self.resolved_tools
                            .insert(stable_id.clone(), (is_error, output.clone()));
                        let result = ToolResultMessage {
                            tool_call_id: stable_id.clone(),
                            tool_name: title.clone().unwrap_or_default(),
                            content: vec![BlockContent::Text(TextContent {
                                text: output.unwrap_or_default(),
                                ..Default::default()
                            })],
                            is_error,
                            ..Default::default()
                        };
                        self.record_history(AgentMessage::ToolResult(Box::new(result)));
                        self.flush_current();
                    }
                    self.publish(MessageStatus::Streaming);
                }
                NormalizedEvent::Plan { items } => {
                    self.plan_part = Some(MessagePart::Tool {
                        id: holt_proto::LIVE_PLAN_TOOL_ID.to_string(),
                        call: DocToolCall::Todo {
                            items: items
                                .into_iter()
                                .map(|(text, done)| TodoItem { text, done })
                                .collect(),
                        },
                        is_error: false,
                        resolved: false,
                        output: None,
                        diff: None,
                        output_ref: None,
                        output_bytes: None,
                        diff_ref: None,
                        diff_stats: None,
                        subagent_ref: None,
                        subagent_status: None,
                        subagent_tail: None,
                        subagent_usage: None,
                        gate: None,
                    });
                    self.publish(MessageStatus::Streaming);
                }
                NormalizedEvent::Usage { used, size } => {
                    crate::usage::record_external_usage(&self.chat, &self.model, used, size);
                }
                NormalizedEvent::AvailableCommands { .. } | NormalizedEvent::Unknown { .. } => {
                    // Composer surfacing for native commands lands with
                    // the UI slice; the stream stays forward-compatible.
                }
            }
        })
    }
}

/// Drives one external Turn from queue dispatch to settlement: window
/// open → handoff/appendix → session ensure → prompt → window seal →
/// TurnEnd. Transcript, History, gate, and usage all land through the
/// same machinery the Holt loop uses.
pub(crate) async fn run_external_turn(service: &EngineService, run: AgentRun) -> TurnEnd {
    run_external_turn_inner(service, run).await
}

async fn run_external_turn_inner(service: &EngineService, run: AgentRun) -> TurnEnd {
    let workflow_requested = run.workflow_requested;
    let AgentRun {
        runtime,
        message_id,
        chat_id,
        chat,
        prompt,
        cwd,
        reasoning,
        resolved,
        timestamp,
        cancel,
        skills,
        invocation,
        permission_mode,
        plan_mode,
        provider_mode,
        search_backend,
        ..
    } = run;
    let crate::execution::ResolvedExecution::Antigravity(antigravity) = &resolved else {
        return TurnEnd::Failed {
            reason: "external executor received a Holt resolution".into(),
        };
    };
    if provider_mode {
        return TurnEnd::Failed {
            reason: "exit Provider Mode before running an external Agent Turn".into(),
        };
    }
    let target = holt_proto::ExecutionTarget::antigravity(
        antigravity.instance_id.clone(),
        antigravity.model.clone(),
        antigravity.reasoning,
    );
    let lease = antigravity.lease.clone();

    // External Turn window opens before the first side effect.
    let window = ExternalTurnWindow::open(
        service.git.clone(),
        &service.data_dir,
        &chat_id,
        &message_id,
        &cwd,
    )
    .await;

    let finish_message_id = message_id.clone();
    let finish = |window: Option<ExternalTurnWindow>, quiescent: bool, reason: Option<String>| async move {
        let message_id = &finish_message_id;
        match window {
            Some(window) => window.seal(quiescent, reason).await,
            None => crate::external_checkpoints::ExternalTurnCheckpoint {
                message_id: message_id.clone(),
                coverage: crate::external_checkpoints::Coverage::Incomplete,
                reason: Some("checkpoint store unavailable".into()),
                quiescent,
                head: None,
                files: Vec::new(),
            },
        }
    };

    let Some(record) = service.instance_record(&antigravity.instance_id) else {
        let _ = finish(window, false, Some("agent instance disappeared".into())).await;
        return TurnEnd::Failed {
            reason: format!(
                "Antigravity instance {} is not available",
                antigravity.instance_id
            ),
        };
    };
    let stored_key =
        crate::agents::reveal_api_key(&service.providers.credentials, &antigravity.instance_id)
            .await;
    let env = profile::child_env(
        &service.data_dir,
        &record,
        stored_key.as_deref(),
        &std::env::vars().collect(),
    );
    if let Err(error) =
        crate::agents::ensure_profile_dir(&service.data_dir, &antigravity.instance_id)
    {
        let _ = finish(window, false, Some(error.to_string())).await;
        return TurnEnd::Failed {
            reason: format!("could not prepare the instance profile: {error}"),
        };
    }

    // Shared cross-agent appendix (workspace instructions + skills +
    // host-tool note) — never the Holt-private loop prompt.
    let unadvertised = runtime.unadvertised_skills();
    let (shared_prompt, catalog) = shared_appendix(&skills, &cwd, &unadvertised, plan_mode).await;
    let skill_files: HashMap<String, String> = catalog
        .winners
        .iter()
        .map(|(skill, _)| (skill.file_path.clone(), skill.name.clone()))
        .collect();

    // Handoff from the pre-Turn binding + History snapshot.
    let binding_before = service.antigravity_sessions.binding(&chat_id).await;
    let needs_handoff = binding_before
        .as_ref()
        .is_some_and(|binding| crate::handoff::needs_handoff(&binding.agent, &target.agent));
    let handoff_prefix = if needs_handoff {
        let history = chat.history.read().unwrap_or_else(|e| e.into_inner());
        let goal_state = crate::handoff::goal_objective_from(&history);
        let plan_state = plan_mode.then(|| {
            "Holt Plan Mode is active: read-only exploration, then submit the plan for approval."
                .to_string()
        });
        let context = crate::handoff::generate_handoff(
            &history,
            plan_state,
            goal_state,
            cwd.clone(),
            &prompt,
        );
        drop(history);
        format!("{}\n\n", crate::handoff::format_handoff_prompt(&context))
    } else {
        String::new()
    };

    // The user prompt joins History at Turn start (as the Holt loop does).
    if !chat
        .history
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|m| matches!(m, AgentMessage::User(u) if u.timestamp == timestamp))
    {
        let user_message = AgentMessage::User(UserMessage {
            role: Default::default(),
            content: UserContent::Text(prompt.clone()),
            timestamp,
        });
        chat.append_history(user_message.clone());
        chat.history
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .push(user_message);
    }

    // Shared parts vec: gate approval cards and sink parts land in the
    // same entry, in order.
    let base_parts: Arc<std::sync::Mutex<Vec<MessagePart>>> =
        Arc::new(std::sync::Mutex::new(invocation.into_iter().collect()));
    let gate = crate::gate::before_tool_call_hook(crate::gate::GateWiring {
        mode: permission_mode,
        chat: chat.clone(),
        base_parts: base_parts.clone(),
        approvals: runtime.approvals.clone(),
        cwd: cwd.clone(),
        review: crate::gate::ReviewTransport {
            model: Default::default(),
            api_key: String::new(),
            stream_fn: runtime
                .stream_fn
                .clone()
                .unwrap_or_else(crate::stream::default_stream_fn),
        },
        cancel: cancel.clone(),
        routines: runtime.routines.get().cloned(),
    });
    let gate = crate::agent::journal_tool_intents(gate, chat.clone());

    let tracker = Arc::new(CallTracker::new());
    let handler = Arc::new(EngineCallHandler {
        gate,
        tracker: tracker.clone(),
        terminals: Arc::new(holt_acp::terminal::TerminalStore::new()),
        segment_id: Arc::new(std::sync::Mutex::new(String::new())),
        plan_mode,
        full_access: permission_mode == ProtoPermissionMode::FullAccess,
        cancel: cancel.clone(),
    });

    // Host MCP bridge for this Turn (tools snapshot minus natives).
    let host_server = build_host_server(
        service,
        &runtime,
        &chat,
        &chat_id,
        &cwd,
        reasoning,
        &skills,
        permission_mode,
        plan_mode,
        workflow_requested,
        search_backend,
        &cancel,
        &tracker,
        &handler,
        &base_parts,
    )
    .await;
    let mcp_servers = host_server
        .as_ref()
        .map(|server| vec![server.acp_server()])
        .unwrap_or_default();

    let request = crate::antigravity::session::SessionOpenRequest {
        target: target.clone(),
        cwd: std::path::PathBuf::from(&cwd),
        mcp_servers,
        append_instructions: Some(shared_prompt),
        opened_by_message_id: message_id.clone(),
        handler: handler.clone(),
    };
    let handle = match service
        .antigravity_sessions
        .ensure_session(&chat_id, &request, lease.clone(), &env)
        .await
    {
        Ok(handle) => handle,
        Err(reason) => {
            let _ = finish(window, false, Some(reason.clone())).await;
            if let Some(server) = host_server {
                server.stop().await;
            }
            return TurnEnd::Failed { reason };
        }
    };

    *handler.segment_id.lock().unwrap_or_else(|e| e.into_inner()) = handle.segment_id.clone();

    // Segment divider (task 29): a fresh segment opens the reply with a
    // notice naming the agent it switched to. Resumed segments and
    // same-instance model changes draw no divider.
    let is_new_segment = binding_before
        .as_ref()
        .map(|binding| binding.segment_id != handle.segment_id)
        .unwrap_or(true);
    if is_new_segment {
        let reasoning_suffix = antigravity
            .reasoning
            .map(|level| format!(" · {}", format!("{level:?}").to_ascii_lowercase()))
            .unwrap_or_default();
        base_parts.lock().unwrap_or_else(|e| e.into_inner()).insert(
            0,
            MessagePart::Notice {
                id: "segment-switch".into(),
                message: format!(
                    "Switched to Antigravity · {} · {}{}",
                    record.name, antigravity.model, reasoning_suffix
                ),
                goal: None,
            },
        );
    }

    let entry_id = uuid::Uuid::new_v4().to_string();
    let mut sink = EngineSink {
        chat: chat.clone(),
        device_id: runtime.device_id.clone(),
        entry_id: entry_id.clone(),
        base_parts: base_parts.clone(),
        current: AssistantMessage::default(),
        cwd: cwd.clone(),
        skill_files,
        cancel: cancel.clone(),
        plan_mode,
        model: antigravity.model.clone(),
        resolved_tools: Default::default(),
        plan_part: None,
        tracker: tracker.clone(),
    };
    sink.publish(MessageStatus::Streaming);

    let prompt_text = format!("{handoff_prefix}{prompt}");
    let outcome = execute_prompt(
        handle.connection().clone(),
        &handle.native_session_id,
        &handle.segment_id,
        vec![holt_acp::schema::ContentBlock::Text(
            holt_acp::schema::TextContent::new(prompt_text),
        )],
        &mut sink,
        &tracker,
        &cancel,
    )
    .await;

    sink.flush_current();
    let final_status = if outcome.cancelled {
        MessageStatus::Aborted
    } else {
        MessageStatus::Complete
    };
    sink.publish(final_status);

    let seal_reason = if outcome.cancelled {
        Some("turn cancelled before settling".to_string())
    } else if !outcome.quiescent {
        Some("external Turn did not quiesce (activity may still be running)".to_string())
    } else {
        None
    };
    let _ = finish(window, outcome.quiescent && !outcome.cancelled, seal_reason).await;
    let _ = service
        .antigravity_sessions
        .mark_settled(&chat_id, &message_id)
        .await;
    if let Some(server) = host_server {
        server.stop().await;
    }

    if outcome.cancelled {
        TurnEnd::Interrupted
    } else if outcome.stop_reason.starts_with("error") {
        TurnEnd::Failed {
            reason: outcome.stop_reason.clone(),
        }
    } else {
        TurnEnd::Succeeded
    }
}

/// The cross-agent appendix: AGENTS.md chain + skills catalog + host
/// tool note (+ the plan protocol when planning). Deliberately excludes
/// the Holt-private loop prompt (`agent::system_prompt`).
async fn shared_appendix(
    skills: &crate::skills::Skills,
    cwd: &str,
    unadvertised: &[String],
    plan_mode: bool,
) -> (String, crate::skills::Catalog) {
    let catalog = skills.catalog(Some(cwd)).await;
    let mut prompt = String::new();
    crate::agent::append_workspace_instructions(&mut prompt, cwd).await;
    let block =
        crate::skills::skills_block_for_context_window(&catalog.winners, None, unadvertised);
    if !block.is_empty() {
        if !prompt.is_empty() {
            prompt.push_str("\n\n");
        }
        prompt.push_str(&block);
    }
    prompt.push_str(
        "\n\n## Holt host tools\n\
         Tools from the `holt` MCP server (web search/fetch, todo, background processes, \
         questions, routines, delegation, workflows) are available alongside your native \
         tools. Holt's Plan and Goal modes govern this conversation when active; native \
         plan/goal-style commands do not replace them.",
    );
    if plan_mode {
        prompt.push_str("\n\n");
        prompt.push_str(&crate::plan_mode::planning_system_block());
    }
    (prompt, catalog)
}

#[allow(clippy::too_many_arguments)]
async fn build_host_server(
    service: &EngineService,
    runtime: &Arc<crate::agent::AgentRuntime>,
    chat: &Arc<ChatRuntime>,
    chat_id: &str,
    cwd: &str,
    reasoning: Option<holt_proto::ReasoningLevel>,
    skills: &crate::skills::Skills,
    permission_mode: ProtoPermissionMode,
    plan_mode: bool,
    _workflow_requested: bool,
    search_backend: Option<Arc<dyn crate::tools::SearchBackend>>,
    cancel: &CancellationToken,
    tracker: &Arc<CallTracker>,
    handler: &Arc<EngineCallHandler>,
    base_parts: &Arc<std::sync::Mutex<Vec<MessagePart>>>,
) -> Option<crate::host_mcp::HostMcpServer> {
    let _ = (service, base_parts);
    let assembled = crate::agent::assemble_main_context(
        String::new(),
        crate::agent::MainContextAssembly {
            runtime: runtime.clone(),
            chat: chat.clone(),
            chat_id: chat_id.to_string(),
            cwd: cwd.to_string(),
            reasoning,
            model: Default::default(),
            api_key: String::new(),
            skills: skills.clone(),
            permission_mode,
            plan_mode,
            provider_mode: false,
            workflow_requested: _workflow_requested,
            include_mcp: true,
            search_backend,
            providers: None,
            attribution: None,
            stream_fn: runtime
                .stream_fn
                .clone()
                .unwrap_or_else(crate::stream::default_stream_fn),
            cancel: cancel.clone(),
            base_parts: base_parts.clone(),
            entry_id: String::new(),
        },
    )
    .await;
    let tools: Vec<_> = assembled
        .tools
        .into_iter()
        .filter(|tool| !matches!(tool.name.as_str(), "read" | "write" | "edit" | "bash"))
        .collect();
    if tools.is_empty() {
        return None;
    }
    let authorizer: Arc<dyn crate::host_mcp::HostCallAuthorizer> = Arc::new(GateAuthorizer {
        handler: handler.clone(),
    });
    crate::host_mcp::HostMcpServer::start(
        crate::host_mcp::HostMcpConfig::new(tools, authorizer).with_tracker(tracker.clone()),
    )
    .await
    .ok()
}

struct GateAuthorizer {
    handler: Arc<EngineCallHandler>,
}

impl crate::host_mcp::HostCallAuthorizer for GateAuthorizer {
    fn authorize<'a>(
        &'a self,
        call: crate::host_mcp::HostToolCallView,
    ) -> holt_acp::BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.handler
                .authorize(&call.name, &call.stable_id, call.arguments)
                .await
        })
    }
}
