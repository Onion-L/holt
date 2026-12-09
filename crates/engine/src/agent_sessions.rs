//! Native agent-session bindings (tech-design §3.1): one record per
//! Chat at `agent-sessions/<chatId>.json` pinning the current segment —
//! a continuous span of execution by one Agent/instance.
//!
//! A segment survives model and thinking changes inside the same
//! instance (those are `session/set_config_option` on the live native
//! session); it ends only when the Agent or instance changes. The
//! binding is written `creating` before the first prompt is sent and
//! `ready` once the native session exists, with the opening message id
//! as the idempotency key, so a crash/retry never mints a second segment
//! for the same opening. Chat transcripts never depend on these files:
//! losing one only costs a fresh native session, never conversation.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use holt_proto::AgentRef;
use serde::{Deserialize, Serialize};

use crate::EngineError;

fn err(message: impl Into<String>) -> EngineError {
    EngineError::Other(message.into())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SessionBindingState {
    Creating,
    Ready,
    Replacing,
    Closed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSessionBinding {
    pub segment_id: String,
    pub agent: AgentRef,
    pub native_session_id: String,
    pub cwd: PathBuf,
    /// Digest of the runtime release the native session was opened
    /// under (managed installs are content-addressed); empty for an
    /// unmanaged PATH binary whose version probe recorded none.
    #[serde(default)]
    pub runtime_release_digest: String,
    /// The Turn message that opened this segment — the idempotency key
    /// for session creation (retrying the same opening reuses it).
    pub opened_by_message_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_settled_message_id: Option<String>,
    pub state: SessionBindingState,
}

impl AgentSessionBinding {
    pub fn instance_id(&self) -> Option<&str> {
        self.agent.instance_id()
    }

    /// Whether this binding can serve a Turn for `agent` as-is: same
    /// Agent/instance and not on its way out. Model changes never reach
    /// here — they keep the segment (REQ-05).
    pub fn serves(&self, agent: &AgentRef) -> bool {
        self.agent.same_execution(agent)
            && matches!(
                self.state,
                SessionBindingState::Creating | SessionBindingState::Ready
            )
    }
}

/// All chat bindings under `<data_dir>/agent-sessions/`.
#[derive(Debug, Default)]
pub struct AgentSessionStore {
    dir: PathBuf,
    bindings: BTreeMap<String, AgentSessionBinding>,
    /// Files that failed to parse at load, named for diagnostics. A
    /// corrupt binding only forces its chat into a fresh segment.
    pub load_errors: Vec<String>,
}

impl AgentSessionStore {
    pub fn dir_in(data_dir: &Path) -> PathBuf {
        data_dir.join("agent-sessions")
    }

    fn binding_path(dir: &Path, chat_id: &str) -> Result<PathBuf, EngineError> {
        if !crate::store::id_is_path_safe(chat_id) {
            return Err(err(format!("chat id {chat_id} cannot name a session file")));
        }
        Ok(dir.join(format!("{chat_id}.json")))
    }

    /// Loads every binding file in the directory. Missing directory is
    /// an empty store; individual corrupt files are skipped and named
    /// in `load_errors` (startup must not fail over one chat's binding).
    pub fn load_dir(data_dir: &Path) -> Self {
        let dir = Self::dir_in(data_dir);
        let mut store = Self {
            dir,
            bindings: BTreeMap::new(),
            load_errors: Vec::new(),
        };
        let entries = match std::fs::read_dir(&store.dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return store,
            Err(error) => {
                store
                    .load_errors
                    .push(format!("read agent-sessions dir: {error}"));
                return store;
            }
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let chat_id = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_string();
            match std::fs::read(&path).and_then(|bytes| {
                serde_json::from_slice::<AgentSessionBinding>(&bytes).map_err(std::io::Error::other)
            }) {
                Ok(binding) => {
                    store.bindings.insert(chat_id, binding);
                }
                Err(error) => store
                    .load_errors
                    .push(format!("{}: {error}", path.display())),
            }
        }
        store
    }

    pub fn get_binding(&self, chat_id: &str) -> Option<&AgentSessionBinding> {
        self.bindings.get(chat_id)
    }

    /// `true` when the next Turn for `agent` needs a new segment (no
    /// binding, a different Agent/instance, or the old one is closing).
    pub fn needs_new_segment(&self, chat_id: &str, agent: &AgentRef) -> bool {
        match self.bindings.get(chat_id) {
            Some(binding) => !binding.serves(agent),
            None => true,
        }
    }

    pub fn list_all(&self) -> Vec<(&String, &AgentSessionBinding)> {
        self.bindings.iter().collect()
    }

    /// Opens a new segment for the chat in `creating` state and persists
    /// it before the native session is used. Any previous binding is
    /// replaced on disk — callers switching agents mark the old one
    /// `replacing` first (task 11) so a crash mid-switch is legible.
    /// Returns the new segment id.
    #[allow(clippy::too_many_arguments)]
    pub fn create_binding(
        &mut self,
        chat_id: &str,
        agent: AgentRef,
        native_session_id: impl Into<String>,
        cwd: impl Into<PathBuf>,
        runtime_release_digest: impl Into<String>,
        opened_by_message_id: impl Into<String>,
    ) -> Result<String, EngineError> {
        Self::binding_path(&self.dir, chat_id)?;
        let binding = AgentSessionBinding {
            segment_id: uuid::Uuid::new_v4().to_string(),
            agent,
            native_session_id: native_session_id.into(),
            cwd: cwd.into(),
            runtime_release_digest: runtime_release_digest.into(),
            opened_by_message_id: opened_by_message_id.into(),
            last_settled_message_id: None,
            state: SessionBindingState::Creating,
        };
        let segment_id = binding.segment_id.clone();
        self.bindings.insert(chat_id.to_string(), binding);
        self.persist(chat_id)?;
        Ok(segment_id)
    }

    /// Swaps the native session id inside the *same* segment (crash
    /// recovery: a `creating` binding whose native session cannot be
    /// resumed is re-opened under the same segment and opening message).
    pub fn replace_native_session(
        &mut self,
        chat_id: &str,
        native_session_id: impl Into<String>,
    ) -> Result<(), EngineError> {
        let binding = self
            .bindings
            .get_mut(chat_id)
            .ok_or_else(|| err(format!("no agent session binding for chat {chat_id}")))?;
        let previous = binding.native_session_id.clone();
        binding.native_session_id = native_session_id.into();
        match self.persist(chat_id) {
            Ok(()) => Ok(()),
            Err(error) => {
                self.bindings
                    .get_mut(chat_id)
                    .expect("checked above")
                    .native_session_id = previous;
                Err(error)
            }
        }
    }

    pub fn mark_ready(&mut self, chat_id: &str) -> Result<(), EngineError> {
        self.transition(chat_id, SessionBindingState::Ready)
    }

    pub fn mark_replacing(&mut self, chat_id: &str) -> Result<(), EngineError> {
        self.transition(chat_id, SessionBindingState::Replacing)
    }

    pub fn mark_closed(&mut self, chat_id: &str) -> Result<(), EngineError> {
        self.transition(chat_id, SessionBindingState::Closed)
    }

    fn transition(&mut self, chat_id: &str, state: SessionBindingState) -> Result<(), EngineError> {
        let binding = self
            .bindings
            .get_mut(chat_id)
            .ok_or_else(|| err(format!("no agent session binding for chat {chat_id}")))?;
        let previous = binding.state;
        binding.state = state;
        match self.persist(chat_id) {
            Ok(()) => Ok(()),
            Err(error) => {
                self.bindings.get_mut(chat_id).expect("checked above").state = previous;
                Err(error)
            }
        }
    }

    /// Records the newest settled Turn of this segment (crash-recovery
    /// bookkeeping for task 11: what the native session has provably
    /// finished).
    pub fn mark_settled(
        &mut self,
        chat_id: &str,
        message_id: impl Into<String>,
    ) -> Result<(), EngineError> {
        let binding = self
            .bindings
            .get_mut(chat_id)
            .ok_or_else(|| err(format!("no agent session binding for chat {chat_id}")))?;
        let previous = binding.last_settled_message_id.clone();
        binding.last_settled_message_id = Some(message_id.into());
        match self.persist(chat_id) {
            Ok(()) => Ok(()),
            Err(error) => {
                self.bindings
                    .get_mut(chat_id)
                    .expect("checked above")
                    .last_settled_message_id = previous;
                Err(error)
            }
        }
    }

    /// Drops a chat's binding file (chat deletion). Missing is fine.
    pub fn delete_binding(&mut self, chat_id: &str) -> Result<(), EngineError> {
        self.bindings.remove(chat_id);
        let path = Self::binding_path(&self.dir, chat_id)?;
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    fn persist(&self, chat_id: &str) -> Result<(), EngineError> {
        let path = Self::binding_path(&self.dir, chat_id)?;
        let binding = self
            .bindings
            .get(chat_id)
            .ok_or_else(|| err(format!("no agent session binding for chat {chat_id}")))?;
        let bytes = serde_json::to_vec_pretty(binding)
            .map_err(|e| err(format!("could not serialize session binding: {e}")))?;
        std::fs::create_dir_all(&self.dir)?;
        let temp = self
            .dir
            .join(format!(".{}.json.{}.tmp", chat_id, uuid::Uuid::new_v4()));
        let write = (|| -> std::io::Result<()> {
            let mut file = std::fs::File::create(&temp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&temp, &path)
        })();
        if write.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        write.map_err(EngineError::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn antigravity(instance: &str) -> AgentRef {
        AgentRef::Antigravity {
            instance_id: instance.into(),
        }
    }

    #[test]
    fn lifecycle_persists_and_segments_follow_agent_identity() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = AgentSessionStore::load_dir(dir.path());
        assert!(store.needs_new_segment("chat-1", &AgentRef::Holt));

        let segment = store
            .create_binding(
                "chat-1",
                antigravity("work"),
                "native-1",
                "/repo",
                "digest-1",
                "msg-1",
            )
            .unwrap();
        let binding = store.get_binding("chat-1").unwrap();
        assert_eq!(binding.segment_id, segment);
        assert_eq!(binding.state, SessionBindingState::Creating);
        assert_eq!(binding.instance_id(), Some("work"));
        // Same instance still serves (model changes included)…
        assert!(!store.needs_new_segment("chat-1", &antigravity("work")));
        // …another instance or the Holt Agent does not.
        assert!(store.needs_new_segment("chat-1", &antigravity("personal")));
        assert!(store.needs_new_segment("chat-1", &AgentRef::Holt));

        store.mark_ready("chat-1").unwrap();
        store.mark_settled("chat-1", "msg-2").unwrap();

        // Reload: durable across a restart.
        let reloaded = AgentSessionStore::load_dir(dir.path());
        let binding = reloaded.get_binding("chat-1").unwrap();
        assert_eq!(binding.state, SessionBindingState::Ready);
        assert_eq!(binding.last_settled_message_id.as_deref(), Some("msg-2"));
        assert_eq!(binding.native_session_id, "native-1");
        assert_eq!(binding.runtime_release_digest, "digest-1");
        assert_eq!(binding.opened_by_message_id, "msg-1");

        // Replacing → the segment no longer serves; a fresh create mints
        // a new segment id for the new agent.
        let mut store = reloaded;
        store.mark_replacing("chat-1").unwrap();
        assert!(store.needs_new_segment("chat-1", &antigravity("work")));
        store.mark_closed("chat-1").unwrap();
        assert!(store.needs_new_segment("chat-1", &antigravity("work")));
        let next = store
            .create_binding("chat-1", AgentRef::Holt, "native-2", "/repo", "", "msg-3")
            .unwrap();
        assert_ne!(next, segment);
    }

    #[test]
    fn corrupt_binding_file_is_skipped_and_named() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = AgentSessionStore::dir_in(dir.path());
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(sessions.join("chat-bad.json"), "{oops").unwrap();
        std::fs::write(sessions.join("notes.txt"), "ignored").unwrap();
        let store = AgentSessionStore::load_dir(dir.path());
        assert!(store.get_binding("chat-bad").is_none());
        assert_eq!(store.load_errors.len(), 1);
        assert!(store.load_errors[0].contains("chat-bad.json"));
    }

    #[test]
    fn unsafe_chat_ids_cannot_name_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = AgentSessionStore::load_dir(dir.path());
        assert!(
            store
                .create_binding("../escape", AgentRef::Holt, "n", "/r", "", "m")
                .is_err()
        );
        assert!(store.get_binding("../escape").is_none());
    }

    #[test]
    fn delete_binding_removes_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = AgentSessionStore::load_dir(dir.path());
        store
            .create_binding("chat-9", AgentRef::Holt, "n", "/r", "", "m1")
            .unwrap();
        let path = AgentSessionStore::dir_in(dir.path()).join("chat-9.json");
        assert!(path.exists());
        store.delete_binding("chat-9").unwrap();
        assert!(!path.exists());
        assert!(store.get_binding("chat-9").is_none());
        // Deleting twice is not an error.
        store.delete_binding("chat-9").unwrap();
    }
}
