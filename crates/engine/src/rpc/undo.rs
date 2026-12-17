//! What a Turn restore and a rewind share about the other writers of the
//! paths they put back (dynamic-orchestration task 20): which conversation
//! the undo belongs to, when the undone Turn started, how the reply names
//! a writer, and the workspace locks the writes run under. The cross-write
//! rule itself is [`crate::orchestration::cross_writes`].

use std::path::{Path, PathBuf};
use std::sync::Arc;

use holt_doc::SessionMessageEntry;
use holt_rpc::RpcError;

use crate::EngineService;
use crate::orchestration::cross_writes::{Names, Undoer};
use crate::orchestration::writes::WriteCoordinator;

/// How long an undo's locks wait for an open command window before the
/// undo refuses: a short command (a test, a build step) finishes and the
/// undo goes through; a long one is named instead of waited out.
const UNDO_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

impl EngineService {
    /// The conversation an undo of `chat_id` belongs to: a task's runs,
    /// or a main chat's Turns.
    pub(super) fn undoer_of(&self, chat_id: &str) -> Undoer {
        let task = self
            .runtime
            .loaded_chat(chat_id)
            .and_then(|chat| chat.task.as_ref().map(|task| task.root_chat_id.clone()));
        match task {
            Some(root_chat_id) => Undoer::Task {
                root_chat_id,
                task_id: chat_id.to_string(),
            },
            None => Undoer::Chat {
                chat_id: chat_id.to_string(),
            },
        }
    }

    /// When the message `message_id` was sent — where its Turn's before
    /// side was taken. A message no transcript holds leaves no bound, and
    /// the restore falls back to the disk check alone.
    pub(super) fn turn_started_at(&self, chat_id: &str, message_id: &str) -> Option<i64> {
        let started_at = |entries: &[SessionMessageEntry]| {
            entries
                .iter()
                .find(|entry| entry.id == message_id)
                .map(|entry| entry.created_at)
        };
        if let Some(chat) = self.runtime.loaded_chat(chat_id) {
            return started_at(&chat.transcript.read().unwrap_or_else(|e| e.into_inner()));
        }
        crate::store::load_transcript(&self.data_dir, chat_id)
            .ok()
            .and_then(|entries| started_at(&entries))
    }

    /// How an undo's reply names writers — read once per request.
    pub(super) fn undo_names(&self) -> Names {
        Names::of(&self.runtime)
    }
}

/// The permits and the path locks an undo holds from its last check of
/// the disk to the end of its file writes; both leave together.
pub(super) struct UndoLocks<'a> {
    pub(super) _shared: Vec<tokio::sync::OwnedRwLockReadGuard<()>>,
    pub(super) _paths: Vec<crate::rpc::KeyedPermit<'a>>,
    /// The workspaces held — what the undo's records note.
    pub(super) chain: Vec<Arc<crate::orchestration::writes::Workspace>>,
}

/// Take an undo's locks over `landings` under `workdir`
/// ([`WriteCoordinator::hold_undo`]). A workspace a command window still
/// holds after the wait refuses the undo, naming who holds it — the
/// phrase "the workspace is busy" is what the UI matches.
pub(super) async fn hold_for_undo<'a>(
    coordinator: &'a WriteCoordinator,
    workdir: &Path,
    landings: &[PathBuf],
) -> Result<UndoLocks<'a>, RpcError> {
    let (_shared, _paths, chain) = coordinator
        .hold_undo(workdir, landings, UNDO_LOCK_WAIT)
        .await
        .map_err(|holders| {
            RpcError::Failed(format!(
                "the workspace is busy — {} {}; try again when it finishes",
                holders.join(", "),
                if holders.len() == 1 {
                    "is running a command"
                } else {
                    "are running commands"
                }
            ))
        })?;
    Ok(UndoLocks {
        _shared,
        _paths,
        chain,
    })
}

/// Record an undo's file writes under its conversation — one record per
/// path from the version it held when the locks were taken — so a stale
/// refusal elsewhere can name who moved the file. A conversation-only
/// undo (`None`) wrote nothing.
pub(super) fn record_undo(
    coordinator: &WriteCoordinator,
    undoer: &Undoer,
    run_id: &str,
    kind: &'static str,
    before: &[(PathBuf, crate::orchestration::writes::ContentVersion)],
    locks: Option<&UndoLocks<'_>>,
) {
    if let Some(locks) = locks {
        coordinator.settle_undo(&undoer.writer(), run_id, kind, before, &locks.chain);
    }
}
