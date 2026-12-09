//! External Turn checkpoints (tech-design §3.10): the Turn-level Git
//! window that makes a native agent's Turn rewindable — or provably
//! not.
//!
//! At admission the window captures HEAD plus the stored before-side of
//! every uncommitted path (the same measurement bash windows use). At
//! settle, after the executor reports quiescence, every path changed
//! since the window opened is recorded with exact before/after blobs
//! in the chat's object store. Three coverage states:
//!
//! - `Open` — Turn started, not yet sealed (a crash here must refuse
//!   rewind, never guess);
//! - `Complete` — quiescent, and every change measured (an empty file
//!   list is a *proven* no-change Turn, distinct from "unknown");
//! - `Incomplete(reason)` — background activity, a missing baseline,
//!   an unrecordable file, or a failed measurement. Rewind refuses
//!   the whole operation on any such Turn (task 16).
//!
//! Client-served fs/terminal writes need no per-call recording here:
//! the window scan at seal time covers every synchronized write in
//! the worktree whether or not it passed through a client handler.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::git::{CheckpointFile, CheckpointSide, Git, WindowStart};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Coverage {
    Open,
    Complete,
    Incomplete,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ExternalTurnCheckpoint {
    pub message_id: String,
    pub coverage: Coverage,
    /// Why coverage is incomplete (human-readable, shown by rewind).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Whether the executor proved the Turn was still at seal time.
    #[serde(default)]
    pub quiescent: bool,
    /// HEAD at window open, when the worktree has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// Every measured change (repo-relative paths, exact sides).
    #[serde(default)]
    pub files: Vec<CheckpointFile>,
}

#[allow(dead_code)]
impl ExternalTurnCheckpoint {
    fn new(message_id: &str, coverage: Coverage) -> Self {
        Self {
            message_id: message_id.to_string(),
            coverage,
            reason: None,
            quiescent: false,
            head: None,
            files: Vec::new(),
        }
    }

    pub(crate) fn is_restorable(&self) -> bool {
        self.coverage == Coverage::Complete
    }

    /// The recorded refusal reason for an incomplete/open checkpoint.
    pub(crate) fn refusal_reason(&self) -> String {
        match self.coverage {
            Coverage::Complete => "checkpoint is complete".into(),
            Coverage::Open => "external Turn was still open (interrupted before it settled)".into(),
            Coverage::Incomplete => self
                .reason
                .clone()
                .unwrap_or_else(|| "external Turn coverage is incomplete".into()),
        }
    }
}

/// Per-chat persistence: `checkpoints/<chatId>/external-turns/<messageId>.json`.
#[derive(Debug, Clone)]
pub(crate) struct ExternalCheckpointStore {
    dir: PathBuf,
}

#[allow(dead_code)] // exercised by tests now; the executor wiring (task 19) is the production caller
impl ExternalCheckpointStore {
    pub(crate) fn new(data_dir: &Path, chat_id: &str) -> Option<Self> {
        crate::checkpoints::chat_dir(data_dir, chat_id).map(|chat_dir| Self {
            dir: chat_dir.join("external-turns"),
        })
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// The chat object store the window blobs live in (shared with
    /// StepLog, so rewind reads one store).
    pub(crate) fn objects_dir(&self) -> PathBuf {
        self.dir
            .parent()
            .expect("external-turns sits in the chat dir")
            .join("objects")
    }

    fn path_for(&self, message_id: &str) -> Option<PathBuf> {
        crate::store::id_is_path_safe(message_id)
            .then(|| self.dir.join(format!("{message_id}.json")))
    }

    pub(crate) fn save(&self, record: &ExternalTurnCheckpoint) -> Result<(), String> {
        let path = self
            .path_for(&record.message_id)
            .ok_or_else(|| format!("message id {} cannot name a checkpoint", record.message_id))?;
        let bytes = serde_json::to_vec_pretty(record)
            .map_err(|e| format!("serialize external checkpoint: {e}"))?;
        std::fs::create_dir_all(&self.dir)
            .map_err(|e| format!("create external-turns dir: {e}"))?;
        let temp = self.dir.join(format!(".{}.tmp", uuid::Uuid::new_v4()));
        let write = (|| -> std::io::Result<()> {
            std::fs::write(&temp, &bytes)?;
            std::fs::rename(&temp, &path)
        })();
        if write.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        write.map_err(|e| format!("write external checkpoint: {e}"))
    }

    pub(crate) fn load(&self, message_id: &str) -> Option<ExternalTurnCheckpoint> {
        let path = self.path_for(message_id)?;
        let bytes = std::fs::read(path).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Every stored checkpoint, message-id order. Corrupt files are
    /// skipped (their absence reads as missing coverage downstream —
    /// the safe direction).
    pub(crate) fn list(&self) -> Vec<ExternalTurnCheckpoint> {
        let mut out = Vec::new();
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return out;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Some(message_id) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if let Some(record) = self.load(message_id) {
                out.push(record);
            }
        }
        out.sort_by(|a, b| a.message_id.cmp(&b.message_id));
        out
    }

    pub(crate) fn delete(&self, message_id: &str) {
        if let Some(path) = self.path_for(message_id) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// One Turn's open window. `open` at admission, `seal` at settle.
pub(crate) struct ExternalTurnWindow {
    store: ExternalCheckpointStore,
    git: Git,
    cwd: String,
    window: WindowStart,
    message_id: String,
}

#[allow(dead_code)] // driven by the external executor wiring (task 19)
impl ExternalTurnWindow {
    /// Opens the window before the first external side effect: captures
    /// HEAD and stores the before-side of every uncommitted path. A
    /// non-Git folder (or store failure) yields a window with no start —
    /// the Turn still runs, but it can never seal Complete.
    pub(crate) async fn open(
        git: Git,
        data_dir: &Path,
        chat_id: &str,
        message_id: &str,
        cwd: &str,
    ) -> Option<Self> {
        let store = ExternalCheckpointStore::new(data_dir, chat_id)?;
        let window = git.window_start(cwd, Some(store.objects_dir())).await;
        let mut window_self = Self {
            store,
            git,
            cwd: cwd.to_string(),
            window,
            message_id: message_id.to_string(),
        };
        // Persist the Open record now: a crash after this point leaves
        // explicit incomplete coverage, never a silent gap.
        let mut record = ExternalTurnCheckpoint::new(message_id, Coverage::Open);
        record.head = window_self.head();
        let _ = window_self.store.save(&record);
        // Keep the in-memory record minimal; seal recomputes from the
        // window, so nothing else needs carrying.
        window_self.window.sections.shrink_to_fit();
        Some(window_self)
    }

    fn head(&self) -> Option<String> {
        match &self.window.start {
            Some(crate::git::CallStart::Window { head, .. }) => head.clone(),
            _ => None,
        }
    }

    /// Seals the window after the executor settles. `quiescent` is the
    /// executor's proof that nothing is still running; `reason`
    /// overrides the incomplete explanation when the caller knows more
    /// (permission bypass, still-active background work, …).
    pub(crate) async fn seal(
        self,
        quiescent: bool,
        reason: Option<String>,
    ) -> ExternalTurnCheckpoint {
        let mut record = ExternalTurnCheckpoint::new(&self.message_id, Coverage::Incomplete);
        record.head = self.head();
        record.quiescent = quiescent;

        let finish = |record: ExternalTurnCheckpoint| {
            let _ = self.store.save(&record);
            record
        };

        if self.window.start.is_none() {
            record.reason = Some(
                reason.unwrap_or_else(|| "no git baseline to measure the Turn against".into()),
            );
            return finish(record);
        }
        if !quiescent {
            record.reason = Some(reason.unwrap_or_else(|| {
                "external Turn did not quiesce (activity may still be running)".into()
            }));
            return finish(record);
        }

        // Every path touched since the window opened: uncommitted at
        // either end. Renames appear as delete+add pairs (git2 window
        // semantics), which restore correctly as before/after sides.
        let now_sections = self.git.changed_sections(&self.cwd).await;
        let paths: HashSet<String> = self
            .window
            .sections
            .keys()
            .chain(now_sections.keys())
            .cloned()
            .collect();
        let mut paths: Vec<String> = paths.into_iter().collect();
        paths.sort();

        let files = match self
            .git
            .window_checkpoint(&self.cwd, self.store.objects_dir(), self.window, paths)
            .await
        {
            Ok(Some(files)) => files,
            Ok(None) | Err(_) => {
                record.reason = Some("window measurement failed at seal time".into());
                return finish(record);
            }
        };

        // An Omitted side (over the size cap or not a regular file)
        // cannot be restored byte-exactly — refuse to call it complete.
        if let Some(file) = files.iter().find(|f| {
            matches!(f.before, CheckpointSide::Omitted)
                || matches!(f.after, CheckpointSide::Omitted)
        }) {
            record.reason = Some(format!(
                "file {} is too large or not a regular file to record exactly",
                file.path
            ));
            record.files = files;
            return finish(record);
        }

        record.coverage = Coverage::Complete;
        record.files = files;
        finish(record)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn run_git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    fn repo(dir: &Path) {
        run_git(dir, &["init", "-q"]);
        std::fs::write(dir.join("tracked.txt"), "v1\n").unwrap();
        run_git(dir, &["add", "."]);
        run_git(dir, &["commit", "-qm", "init"]);
    }

    #[tokio::test]
    async fn complete_window_records_exact_changes() {
        let dir = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        repo(dir.path());
        std::fs::write(dir.path().join("gone.txt"), "x\n").unwrap();
        run_git(dir.path(), &["add", "gone.txt"]);
        run_git(dir.path(), &["commit", "-qm", "seed gone"]);
        // Dirty a tracked file before the Turn (window must capture it
        // as the before side, not HEAD).
        std::fs::write(dir.path().join("tracked.txt"), "v1 dirty\n").unwrap();

        let git_engine = Git::new();
        let window = ExternalTurnWindow::open(
            git_engine.clone(),
            data.path(),
            "chat-1",
            "msg-1",
            dir.path().to_str().unwrap(),
        )
        .await
        .unwrap();

        // The native Turn: modify tracked, add new, delete another.
        std::fs::write(dir.path().join("tracked.txt"), "v2\n").unwrap();
        std::fs::write(dir.path().join("added.txt"), "new\n").unwrap();
        std::fs::remove_file(dir.path().join("gone.txt")).unwrap();

        let record = window.seal(true, None).await;
        assert_eq!(record.coverage, Coverage::Complete, "{record:?}");
        assert!(record.quiescent);
        let by_path: std::collections::BTreeMap<&str, &CheckpointFile> =
            record.files.iter().map(|f| (f.path.as_str(), f)).collect();
        assert!(by_path.contains_key("tracked.txt"), "{by_path:?}");
        assert!(by_path.contains_key("added.txt"), "{by_path:?}");
        assert!(by_path.contains_key("gone.txt"), "{by_path:?}");
        assert!(matches!(
            by_path["added.txt"].before,
            CheckpointSide::Absent
        ));
        assert!(matches!(by_path["gone.txt"].after, CheckpointSide::Absent));

        // The dirty tracked file's before side is the worktree content
        // at window open ("v1 dirty"), not HEAD ("v1").
        let CheckpointSide::Blob { id } = &by_path["tracked.txt"].before else {
            panic!(
                "tracked before side should be a blob: {:?}",
                by_path["tracked.txt"].before
            );
        };
        let store_dir = data
            .path()
            .join("checkpoints")
            .join("chat-1")
            .join("objects");
        let blob = Command::new("git")
            .args([
                "--git-dir",
                store_dir.to_str().unwrap(),
                "cat-file",
                "-p",
                id,
            ])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&blob.stdout), "v1 dirty\n");

        // Persisted + reloadable through the store.
        let store = ExternalCheckpointStore::new(data.path(), "chat-1").unwrap();
        let loaded = store.load("msg-1").expect("sealed record on disk");
        assert_eq!(loaded, record);
    }

    #[tokio::test]
    async fn empty_turn_seals_complete_with_no_files() {
        let dir = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        repo(dir.path());
        let window = ExternalTurnWindow::open(
            Git::new(),
            data.path(),
            "chat-1",
            "msg-empty",
            dir.path().to_str().unwrap(),
        )
        .await
        .unwrap();
        let record = window.seal(true, None).await;
        assert_eq!(record.coverage, Coverage::Complete);
        assert!(record.files.is_empty(), "proven no-change, not unknown");
    }

    #[tokio::test]
    async fn non_quiescent_turn_seals_incomplete() {
        let dir = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        repo(dir.path());
        let window = ExternalTurnWindow::open(
            Git::new(),
            data.path(),
            "chat-1",
            "msg-busy",
            dir.path().to_str().unwrap(),
        )
        .await
        .unwrap();
        std::fs::write(dir.path().join("later.txt"), "still writing\n").unwrap();
        let record = window.seal(false, None).await;
        assert_eq!(record.coverage, Coverage::Incomplete);
        assert!(record.refusal_reason().contains("quiesce"));
        assert!(!record.is_restorable());
    }

    #[tokio::test]
    async fn non_git_folder_seals_incomplete_never_complete() {
        let dir = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("plain.txt"), "x\n").unwrap();
        let window = ExternalTurnWindow::open(
            Git::new(),
            data.path(),
            "chat-1",
            "msg-nogit",
            dir.path().to_str().unwrap(),
        )
        .await
        .unwrap();
        let record = window.seal(true, None).await;
        assert_eq!(record.coverage, Coverage::Incomplete);
        assert!(record.refusal_reason().contains("git baseline"));
    }

    #[test]
    fn open_record_persists_before_seal() {
        // Crash-after-open shape: an Open record on disk (written by
        // open()) reads back non-restorable.
        let dir = tempfile::tempdir().unwrap();
        let store = ExternalCheckpointStore::new(dir.path(), "chat-1").unwrap();
        let mut record = ExternalTurnCheckpoint::new("msg-open", Coverage::Open);
        record.message_id = "msg-open".into();
        store.save(&record).unwrap();
        let loaded = store.load("msg-open").unwrap();
        assert_eq!(loaded.coverage, Coverage::Open);
        assert!(!loaded.is_restorable());
        assert!(loaded.refusal_reason().contains("still open"));
        store.delete("msg-open");
        assert!(store.load("msg-open").is_none());
    }
}
