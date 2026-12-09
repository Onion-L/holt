//! Native session lifecycle (tech-design §3.6): one live ACP connection
//! per chat segment, lazy resume after idle/restart, model changes via
//! `set_config_option` on the same session, and segment replacement on
//! Agent/instance switches.
//!
//! Identity rule: a segment is keyed by `(Agent kind, instance id)`
//! only. Switching model or thinking inside one instance never creates
//! a segment; switching Agent or instance always does (and the caller
//! supplies the handoff appendix for the new segment).
//!
//! Crash posture: bindings persist `creating` before the native session
//! is used and `ready` after it exists. A `creating` binding found at
//! startup resumes by its stored native id when it can, and only mints
//! a replacement native session (same segment, same opening message)
//! when resume is refused — never a second segment for one opening.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use holt_acp::permissions::AcpHandler;
use holt_acp::schema::{McpServer, SessionConfigOption, SessionId};
use holt_proto::{AgentRef, ExecutionTarget};
use tokio::sync::Mutex;

use super::catalog;
use super::profile;
use super::runtime::RuntimeLease;
use crate::agent_sessions::{AgentSessionStore, SessionBindingState};

/// Everything `ensure_session` needs from the caller for one Turn.
#[derive(Clone)]
pub struct SessionOpenRequest {
    pub target: ExecutionTarget,
    pub cwd: PathBuf,
    /// MCP servers the native session may reach (host bridge, task 14).
    pub mcp_servers: Vec<McpServer>,
    /// Cross-agent instruction appendix for a *new* segment (task 15
    /// builds the text; the wire shape is the Antigravity-declared
    /// `_meta` append — never an override of the native base prompt).
    pub append_instructions: Option<String>,
    /// The Turn message opening this segment (idempotency key).
    pub opened_by_message_id: String,
    /// Client callbacks for connections this call (re)opens. A reused
    /// live connection keeps the handler it was opened with — the
    /// handler is bound to the chat, and segments are per-chat.
    pub handler: Arc<dyn AcpHandler>,
}

/// A live (or resumable) native session handed to the executor.
#[derive(Clone)]
pub struct SessionHandle {
    pub chat_id: String,
    pub segment_id: String,
    pub agent: AgentRef,
    pub native_session_id: SessionId,
    pub lease: RuntimeLease,
    connection: Arc<holt_acp::AcpConnection>,
    /// Last configOptions the runtime reported for this session —
    /// model/thinking currently applied, updated on every switch.
    config_options: Arc<Mutex<Vec<SessionConfigOption>>>,
}

impl SessionHandle {
    pub fn connection(&self) -> &Arc<holt_acp::AcpConnection> {
        &self.connection
    }

    pub fn native_id(&self) -> &str {
        self.native_session_id.0.as_ref()
    }

    pub fn instance_id(&self) -> Option<&str> {
        self.agent.instance_id()
    }

    /// Applies `target`'s model/thinking to the live session when they
    /// differ from what the runtime currently reports. Same-instance
    /// changes only — the caller has already ensured segment identity.
    pub async fn apply_target(&self, target: &ExecutionTarget) -> Result<(), String> {
        let mut options = self.config_options.lock().await;
        let discovered = catalog::parse_config_options(&options);
        let model_config_id = discovered
            .model_config_id
            .clone()
            .ok_or_else(|| "runtime session offers no model config option".to_string())?;
        if discovered.current_model.as_deref() != Some(target.model.as_str()) {
            let response = self
                .connection
                .set_config_option(
                    &self.native_session_id,
                    &model_config_id,
                    holt_acp::session::config_value_id(target.model.clone()),
                )
                .await
                .map_err(|e| e.to_string())?;
            if !response.config_options.is_empty() {
                *options = response.config_options;
            }
        }

        if let Some(level) = target.reasoning {
            let current = catalog::parse_config_options(&options);
            if let Some(choice) = catalog::choice_for_level(&options, level)
                && current.current_thinking.as_deref() != Some(choice.as_str())
                && let Some(thinking_id) = current.thinking_config_id.clone()
            {
                let response = self
                    .connection
                    .set_config_option(
                        &self.native_session_id,
                        &thinking_id,
                        holt_acp::session::config_value_id(choice),
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                if !response.config_options.is_empty() {
                    *options = response.config_options;
                }
            }
        }
        Ok(())
    }
}

struct LiveSession {
    handle: SessionHandle,
}

/// Owns every chat's live connection plus the persisted bindings.
pub struct SessionManager {
    data_dir: PathBuf,
    bindings: Arc<Mutex<AgentSessionStore>>,
    live: Arc<Mutex<BTreeMap<String, LiveSession>>>,
}

impl SessionManager {
    pub fn load(data_dir: &Path) -> Self {
        Self {
            data_dir: data_dir.to_path_buf(),
            bindings: Arc::new(Mutex::new(AgentSessionStore::load_dir(data_dir))),
            live: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// The persisted binding for a chat, if any.
    pub async fn binding(
        &self,
        chat_id: &str,
    ) -> Option<crate::agent_sessions::AgentSessionBinding> {
        self.bindings.lock().await.get_binding(chat_id).cloned()
    }

    fn session_config(&self, request: &SessionOpenRequest) -> holt_acp::SessionConfig {
        let mut config = holt_acp::SessionConfig {
            cwd: request.cwd.clone(),
            mcp_servers: request.mcp_servers.clone(),
            meta: None,
            system_prompt: None,
        };
        if let Some(appendix) = &request.append_instructions {
            // The Antigravity-declared append channel (verified live:
            // _meta.antigravity.systemPrompt.append = true). Sending it
            // as `_meta` never replaces the native base prompt — there
            // is deliberately no override path here.
            let mut prompt_meta = serde_json::Map::new();
            prompt_meta.insert("append".into(), serde_json::Value::String(appendix.clone()));
            let mut antigravity = serde_json::Map::new();
            antigravity.insert(
                "systemPrompt".into(),
                serde_json::Value::Object(prompt_meta),
            );
            let mut meta = serde_json::Map::new();
            meta.insert("antigravity".into(), serde_json::Value::Object(antigravity));
            config.meta = Some(meta);
        }
        config
    }

    async fn connect(
        &self,
        lease: &RuntimeLease,
        env: &BTreeMap<String, String>,
        profile_dir: &Path,
        cwd: &Path,
        handler: Arc<dyn AcpHandler>,
    ) -> Result<Arc<holt_acp::AcpConnection>, String> {
        let options = holt_acp::ConnectOptions::new(lease.path.clone(), cwd.to_path_buf())
            .args(profile::acp_args(profile_dir))
            .env(super::runtime::RuntimeLease::child_env(env.clone()))
            .startup_timeout(Duration::from_secs(20));
        let mut connection = holt_acp::AcpConnection::connect(options, handler)
            .await
            .map_err(|e| e.to_string())?;
        connection
            .initialize(&holt_acp::InitializeOptions::full_client())
            .await
            .map_err(|e| e.to_string())?;
        Ok(Arc::new(connection))
    }

    #[allow(clippy::too_many_arguments)]
    async fn register(
        &self,
        chat_id: &str,
        segment_id: String,
        agent: AgentRef,
        native_session_id: SessionId,
        lease: RuntimeLease,
        connection: Arc<holt_acp::AcpConnection>,
        config_options: Vec<SessionConfigOption>,
    ) -> SessionHandle {
        let handle = SessionHandle {
            chat_id: chat_id.to_string(),
            segment_id,
            agent,
            native_session_id,
            lease,
            connection,
            config_options: Arc::new(Mutex::new(config_options)),
        };
        self.live.lock().await.insert(
            chat_id.to_string(),
            LiveSession {
                handle: handle.clone(),
            },
        );
        handle
    }

    /// Returns a session ready to prompt for `request.target`, creating
    /// or resuming the native session as the binding state dictates and
    /// applying the target's model/thinking.
    pub async fn ensure_session(
        &self,
        chat_id: &str,
        request: &SessionOpenRequest,
        lease: RuntimeLease,
        env: &BTreeMap<String, String>,
    ) -> Result<SessionHandle, String> {
        let agent = request.target.agent.clone();
        let instance_id = agent
            .instance_id()
            .ok_or_else(|| "ensure_session is for external targets".to_string())?
            .to_string();
        let profile_dir = crate::agents::profile_dir(&self.data_dir, &instance_id);
        crate::agents::ensure_profile_dir(&self.data_dir, &instance_id)
            .map_err(|e| e.to_string())?;

        // Fast path: live connection already serving this segment.
        if let Some(handle) = self.live_handle(chat_id).await {
            if handle.connection().is_alive()
                && self
                    .bindings
                    .lock()
                    .await
                    .get_binding(chat_id)
                    .is_some_and(|b| b.serves(&agent))
            {
                handle.apply_target(&request.target).await?;
                return Ok(handle);
            }
            self.close_live(chat_id).await;
        }

        let existing = self.bindings.lock().await.get_binding(chat_id).cloned();

        // Resume paths (ready = lazy resume; creating = crash mid-open).
        if let Some(binding) = &existing
            && binding.serves(&agent)
        {
            let resume_same_segment = binding.state == SessionBindingState::Creating;
            let connection = self
                .connect(
                    &lease,
                    env,
                    &profile_dir,
                    &request.cwd,
                    request.handler.clone(),
                )
                .await?;
            let config = self.session_config(request);
            match connection
                .session_resume(&SessionId::new(binding.native_session_id.clone()), config)
                .await
            {
                Ok(response) => {
                    let handle = self
                        .register(
                            chat_id,
                            binding.segment_id.clone(),
                            agent.clone(),
                            SessionId::new(binding.native_session_id.clone()),
                            lease.clone(),
                            connection,
                            response.config_options.unwrap_or_default(),
                        )
                        .await;
                    self.bindings
                        .lock()
                        .await
                        .mark_ready(chat_id)
                        .map_err(|e| e.to_string())?;
                    handle.apply_target(&request.target).await?;
                    return Ok(handle);
                }
                Err(_) => {
                    let _ = connection.shutdown().await;
                    if !resume_same_segment {
                        // Ready binding whose native session expired:
                        // retire it below and open a new segment.
                        self.bindings
                            .lock()
                            .await
                            .mark_replacing(chat_id)
                            .map_err(|e| e.to_string())?;
                        self.bindings
                            .lock()
                            .await
                            .mark_closed(chat_id)
                            .map_err(|e| e.to_string())?;
                    } else {
                        // Creating: open a replacement native session
                        // under the *same* segment (below), keeping the
                        // opening message as the segment identity.
                        return self
                            .open_into_existing_segment(chat_id, request, &lease, env, &profile_dir)
                            .await;
                    }
                }
            }
        } else if let Some(binding) = &existing {
            // Agent/instance switch: retire the old segment first so a
            // crash here cannot resurrect it as current.
            let _ = binding;
            self.bindings
                .lock()
                .await
                .mark_replacing(chat_id)
                .map_err(|e| e.to_string())?;
            self.bindings
                .lock()
                .await
                .mark_closed(chat_id)
                .map_err(|e| e.to_string())?;
        }

        // New native session, new segment.
        self.open_new_segment(chat_id, request, &lease, env, &profile_dir)
            .await
    }

    async fn open_into_existing_segment(
        &self,
        chat_id: &str,
        request: &SessionOpenRequest,
        lease: &RuntimeLease,
        env: &BTreeMap<String, String>,
        profile_dir: &Path,
    ) -> Result<SessionHandle, String> {
        let connection = self
            .connect(
                lease,
                env,
                profile_dir,
                &request.cwd,
                request.handler.clone(),
            )
            .await?;
        let response = connection
            .session_new(self.session_config(request))
            .await
            .map_err(|e| e.to_string())?;
        let segment_id = {
            let mut bindings = self.bindings.lock().await;
            bindings
                .replace_native_session(chat_id, response.session_id.0.as_ref())
                .map_err(|e| e.to_string())?;
            bindings.mark_ready(chat_id).map_err(|e| e.to_string())?;
            bindings
                .get_binding(chat_id)
                .expect("binding checked by caller")
                .segment_id
                .clone()
        };
        let handle = self
            .register(
                chat_id,
                segment_id,
                request.target.agent.clone(),
                response.session_id.clone(),
                lease.clone(),
                connection,
                response.config_options.unwrap_or_default(),
            )
            .await;
        handle.apply_target(&request.target).await?;
        Ok(handle)
    }

    async fn open_new_segment(
        &self,
        chat_id: &str,
        request: &SessionOpenRequest,
        lease: &RuntimeLease,
        env: &BTreeMap<String, String>,
        profile_dir: &Path,
    ) -> Result<SessionHandle, String> {
        let connection = self
            .connect(
                lease,
                env,
                profile_dir,
                &request.cwd,
                request.handler.clone(),
            )
            .await?;
        let response = connection
            .session_new(self.session_config(request))
            .await
            .map_err(|e| e.to_string())?;
        let segment_id = {
            let mut bindings = self.bindings.lock().await;
            let segment_id = bindings
                .create_binding(
                    chat_id,
                    request.target.agent.clone(),
                    response.session_id.0.as_ref(),
                    request.cwd.clone(),
                    lease.digest.clone(),
                    request.opened_by_message_id.clone(),
                )
                .map_err(|e| e.to_string())?;
            bindings.mark_ready(chat_id).map_err(|e| e.to_string())?;
            segment_id
        };
        let handle = self
            .register(
                chat_id,
                segment_id,
                request.target.agent.clone(),
                response.session_id.clone(),
                lease.clone(),
                connection,
                response.config_options.unwrap_or_default(),
            )
            .await;
        handle.apply_target(&request.target).await?;
        Ok(handle)
    }

    async fn live_handle(&self, chat_id: &str) -> Option<SessionHandle> {
        self.live
            .lock()
            .await
            .get(chat_id)
            .map(|session| session.handle.clone())
    }

    async fn close_live(&self, chat_id: &str) {
        let session = self.live.lock().await.remove(chat_id);
        if let Some(session) = session {
            let _ = session
                .handle
                .connection()
                .session_close(&session.handle.native_session_id)
                .await;
            session.handle.connection().request_close();
        }
    }

    /// Idle close: the process exits, the binding stays `ready`, and the
    /// next Turn lazily resumes (no replay, no new segment).
    pub async fn close_idle(&self, chat_id: &str) {
        self.close_live(chat_id).await;
    }

    /// Hard close for chat deletion: connection ends and the binding
    /// file goes with the chat.
    pub async fn close_for_chat(&self, chat_id: &str) {
        self.close_live(chat_id).await;
        let _ = self.bindings.lock().await.delete_binding(chat_id);
    }

    /// Stops every live session of one instance (disable / sign-out,
    /// REQ-12). Bindings stay for lazy resume if the instance returns.
    pub async fn stop_instance(&self, instance_id: &str) {
        let chats: Vec<String> = self
            .live
            .lock()
            .await
            .iter()
            .filter(|(_, s)| s.handle.instance_id() == Some(instance_id))
            .map(|(chat_id, _)| chat_id.clone())
            .collect();
        for chat_id in chats {
            self.close_live(&chat_id).await;
        }
    }

    /// Crash-recovery replay: `session/load` with events drained until
    /// the stream goes quiet. Replay events are records to reconcile —
    /// task 12 decides settlement from them; nothing here re-executes.
    pub async fn load_replay(
        &self,
        handle: &SessionHandle,
        request: &SessionOpenRequest,
        quiet: Duration,
    ) -> Result<Vec<holt_acp::AcpEvent>, String> {
        let config = self.session_config(request);
        handle
            .connection()
            .session_load(&handle.native_session_id, config)
            .await
            .map_err(|e| e.to_string())?;
        let mut events = Vec::new();
        loop {
            match tokio::time::timeout(quiet, handle.connection().next_event()).await {
                Ok(Some(event)) => events.push(event),
                Ok(None) | Err(_) => break,
            }
        }
        Ok(events)
    }

    /// Records the newest settled Turn on the chat's binding.
    pub async fn mark_settled(&self, chat_id: &str, message_id: &str) -> Result<(), String> {
        self.bindings
            .lock()
            .await
            .mark_settled(chat_id, message_id)
            .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod fake_session_tests {
    use super::*;
    use holt_acp::permissions::DenyAllHandler;
    use holt_proto::ReasoningLevel;
    use std::path::PathBuf;

    const FAKE: &str = r##"
import json, sys
LOG = "__LOG__"
state = {"n": 0, "model": "m1", "thinking": "medium"}
def send(o):
    sys.stdout.write(json.dumps(o) + "\n"); sys.stdout.flush()
def log(line):
    with open(LOG, "a") as f: f.write(line + "\n")
def options():
    return [
        {"id":"model","name":"Model","category":"model","type":"select","currentValue":state["model"],"options":[{"value":"m1","name":"M1"},{"value":"m2","name":"M2"}]},
        {"id":"thinkingLevel","name":"Thinking","category":"thought_level","type":"select","currentValue":state["thinking"],"options":[{"value":"low","name":"Low"},{"value":"medium","name":"Medium"},{"value":"high","name":"High"}]},
    ]
while True:
    line = sys.stdin.readline()
    if not line: sys.exit(0)
    msg = json.loads(line); m = msg.get("method"); mid = msg.get("id"); params = msg.get("params") or {}
    log(m + " " + str(params.get("sessionId","")) + " " + str(params.get("configId","")) + "=" + str(params.get("value","")))
    if m == "initialize":
        send({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":True},"authMethods":[],"agentInfo":{"name":"fake","version":"1.5.27"}}})
    elif m == "session/new":
        state["n"] += 1
        send({"jsonrpc":"2.0","id":mid,"result":{"sessionId":f"native-{state['n']}","configOptions":options()}})
    elif m == "session/resume":
        send({"jsonrpc":"2.0","id":mid,"result":{"configOptions":options()}})
    elif m == "session/set_config_option":
        v = params.get("value")
        if params.get("configId") == "model": state["model"] = v
        elif params.get("configId") == "thinkingLevel": state["thinking"] = v
        send({"jsonrpc":"2.0","id":mid,"result":{"configOptions":options()}})
    elif m == "session/load":
        send({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":params.get("sessionId","native-1"),"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"replayed"}}}})
        send({"jsonrpc":"2.0","id":mid,"result":{"configOptions":options()}})
    elif m == "session/prompt":
        send({"jsonrpc":"2.0","id":mid,"result":{"stopReason":"end_turn"}})
    elif mid is not None:
        send({"jsonrpc":"2.0","id":mid,"result":{}})
"##;

    fn setup(dir: &Path) -> (PathBuf, PathBuf, RuntimeLease) {
        let log = dir.join("methods.log");
        let script = dir.join("agy");
        let body = FAKE.replace("__LOG__", log.to_str().unwrap());
        std::fs::write(&script, format!("#!/usr/bin/env python3\n{body}")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let lease = RuntimeLease::for_test(script);
        (dir.to_path_buf(), log, lease)
    }

    fn request(instance: &str, model: &str, cwd: &Path) -> SessionOpenRequest {
        SessionOpenRequest {
            target: ExecutionTarget::antigravity(
                instance.into(),
                model.into(),
                Some(ReasoningLevel::High),
            ),
            cwd: cwd.to_path_buf(),
            mcp_servers: Vec::new(),
            append_instructions: Some("holt appendix".into()),
            opened_by_message_id: "msg-1".into(),
            handler: Arc::new(DenyAllHandler),
        }
    }

    fn env() -> BTreeMap<String, String> {
        std::env::vars().collect()
    }

    fn log_text(log: &Path) -> String {
        std::fs::read_to_string(log).unwrap_or_default()
    }

    #[tokio::test]
    async fn new_segment_then_reuse_and_model_switch_stay_in_segment() {
        let dir = tempfile::tempdir().unwrap();
        let (_data, log, lease) = setup(dir.path());
        let cwd = dir.path().to_path_buf();
        let manager = SessionManager::load(dir.path());

        let first = manager
            .ensure_session(
                "chat-1",
                &request("work", "m1", &cwd),
                lease.clone(),
                &env(),
            )
            .await
            .unwrap();
        assert_eq!(first.native_id(), "native-1");
        let binding = manager.binding("chat-1").await.unwrap();
        assert_eq!(binding.state, SessionBindingState::Ready);
        assert_eq!(binding.segment_id, first.segment_id);
        assert_eq!(binding.opened_by_message_id, "msg-1");

        // Same instance+model: reused, no second session/new.
        let again = manager
            .ensure_session(
                "chat-1",
                &request("work", "m1", &cwd),
                lease.clone(),
                &env(),
            )
            .await
            .unwrap();
        assert_eq!(again.native_id(), "native-1");
        assert_eq!(log_text(&log).matches("session/new").count(), 1);

        // Model switch same instance: set_config_option, still native-1,
        // thinking applied too (target reasoning High).
        let switched = manager
            .ensure_session(
                "chat-1",
                &request("work", "m2", &cwd),
                lease.clone(),
                &env(),
            )
            .await
            .unwrap();
        assert_eq!(switched.native_id(), "native-1");
        assert_eq!(switched.segment_id, first.segment_id);
        let text = log_text(&log);
        assert!(
            text.contains("session/set_config_option native-1 model=m2"),
            "{text}"
        );
        assert!(text.contains("thinkingLevel=high"), "{text}");
        assert_eq!(text.matches("session/new").count(), 1);
    }

    #[tokio::test]
    async fn idle_close_then_ensure_resumes_same_segment() {
        let dir = tempfile::tempdir().unwrap();
        let (_data, log, lease) = setup(dir.path());
        let cwd = dir.path().to_path_buf();
        let manager = SessionManager::load(dir.path());
        let first = manager
            .ensure_session(
                "chat-1",
                &request("work", "m1", &cwd),
                lease.clone(),
                &env(),
            )
            .await
            .unwrap();
        manager.close_idle("chat-1").await;
        let resumed = manager
            .ensure_session(
                "chat-1",
                &request("work", "m1", &cwd),
                lease.clone(),
                &env(),
            )
            .await
            .unwrap();
        assert_eq!(resumed.native_id(), "native-1");
        assert_eq!(resumed.segment_id, first.segment_id);
        assert!(
            log_text(&log).contains("session/resume native-1"),
            "{}",
            log_text(&log)
        );
    }

    #[tokio::test]
    async fn restart_resumes_from_persisted_binding() {
        let dir = tempfile::tempdir().unwrap();
        let (_data, _log, lease) = setup(dir.path());
        let cwd = dir.path().to_path_buf();
        let segment;
        {
            let manager = SessionManager::load(dir.path());
            let handle = manager
                .ensure_session(
                    "chat-1",
                    &request("work", "m1", &cwd),
                    lease.clone(),
                    &env(),
                )
                .await
                .unwrap();
            segment = handle.segment_id.clone();
            manager.close_idle("chat-1").await;
        }
        let manager = SessionManager::load(dir.path());
        let resumed = manager
            .ensure_session(
                "chat-1",
                &request("work", "m1", &cwd),
                lease.clone(),
                &env(),
            )
            .await
            .unwrap();
        assert_eq!(resumed.segment_id, segment);
        assert_eq!(resumed.native_id(), "native-1");
    }

    #[tokio::test]
    async fn instance_switch_replaces_segment_and_closes_old() {
        let dir = tempfile::tempdir().unwrap();
        let (_data, log, lease) = setup(dir.path());
        let cwd = dir.path().to_path_buf();
        let manager = SessionManager::load(dir.path());
        let first = manager
            .ensure_session(
                "chat-1",
                &request("work", "m1", &cwd),
                lease.clone(),
                &env(),
            )
            .await
            .unwrap();
        let second = manager
            .ensure_session(
                "chat-1",
                &request("personal", "m1", &cwd),
                lease.clone(),
                &env(),
            )
            .await
            .unwrap();
        assert_ne!(second.segment_id, first.segment_id);
        let binding = manager.binding("chat-1").await.unwrap();
        assert_eq!(binding.agent.instance_id(), Some("personal"));
        let text = log_text(&log);
        assert!(text.contains("session/close native-1"), "{text}");
        assert_eq!(text.matches("session/new").count(), 2);
    }

    #[tokio::test]
    async fn load_replay_returns_events_without_executing() {
        let dir = tempfile::tempdir().unwrap();
        let (_data, _log, lease) = setup(dir.path());
        let cwd = dir.path().to_path_buf();
        let manager = SessionManager::load(dir.path());
        let req = request("work", "m1", &cwd);
        let handle = manager
            .ensure_session("chat-1", &req, lease.clone(), &env())
            .await
            .unwrap();
        let events = manager
            .load_replay(&handle, &req, Duration::from_millis(300))
            .await
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].session_id.0.as_ref(), "native-1");
    }
}
