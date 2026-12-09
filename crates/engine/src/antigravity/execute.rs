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
        entries: usize,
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
            entries: plan.entries.len(),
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
        let tracker = CallTracker::new();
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
