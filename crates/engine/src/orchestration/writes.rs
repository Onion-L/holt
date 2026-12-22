//! Cross-environment write coordination (dynamic-orchestration task 17,
//! §3.6 pt 1 — REQ-05, AC-05): every executor that changes a file — a main
//! chat's Turn, a subagent child, a task run, and the user in the built-in
//! editor — goes through one coordinator, keyed by canonical path inside a
//! workspace. Two executors may change different files at once; on one
//! file the later writer works from the newer content, and stale content
//! never overwrites a newer version.
//!
//! How it holds:
//!
//! - **Workspace.** The checkout a path sits in — the work tree's
//!   canonical root, so two environments in one checkout share one entry
//!   and a session worktree is its own — or, without Git, the canonical
//!   directory: the environment's own when the file is under it, else the
//!   file's parent. A path belongs to the deepest registered directory
//!   containing it and is protected by every one up the chain.
//! - **Lock order.** Approval first (the permission gate runs before a
//!   tool executes), then the workspace's SHARED permit, then the path
//!   lock, then the version check, the write, and its record — all inside
//!   the same critical section. Nothing inside it waits on a user or a
//!   model. A command window whose write set cannot be known ahead (bash,
//!   an external tool — task 18) takes the workspace's EXCLUSIVE permit
//!   instead, so known-path writes queue behind it; plain reads and chat
//!   never do, and neither does a write in another workspace. A window
//!   opens with the versions of every path a conversation has read or
//!   wrote under it, and closes by recording the ones that moved — a
//!   failed command's partial writes included — and refreshing the
//!   writer's OWN registrations (a command it ran is its own change; the
//!   writer may go on editing), while every other conversation's read
//!   stands stale. A task that waits for a window is shown waiting on the
//!   file guard; dropping the wait — a cancelled or queued command —
//!   releases everything it held.
//! - **Versions.** A read registers the content version the conversation
//!   saw (a content hash). Before a write the version is re-read under the
//!   path lock: a changed file refuses the write and returns the diff of
//!   the disk against what was read, so the executor re-reads and redoes
//!   the change on the current content; a new file must still be absent.
//!   An existing file with no reliable read version asks for a read first
//!   wherever the workspace is shared — a conversation alone in its
//!   workspace keeps the write tool's ordinary behavior (nothing else
//!   could have changed the file under it, and the rule would cost every
//!   such Turn a round trip).
//! - **Records.** Every landing write appends who wrote what, the before
//!   and after versions, and the call — the attribution the evidence
//!   slice (task 19), the conflict slice (task 22), and a stale refusal's
//!   "changed by" read.
//!
//! Out of reach, by construction: edits made outside the process (an
//! external editor, a background process) take no lock. The version check
//! still sees them — a changed file refuses a stale write — but no record
//! names who changed it, and the refusal says so.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use sha2::{Digest, Sha256};
use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};

use holt_proto::TaskWaitReason;
use tokio_util::sync::CancellationToken;

use crate::orchestration::conflicts::{
    Attempt, Block, Classification, Conflict, FrozenWrite, Intent, RootConflicts, Side, classify,
    frozen_refusal, overlap_paragraph, resolution_refusal, their_change,
};
use crate::orchestration::driver::UserWait;
use crate::orchestration::evidence::{
    CommandOutcome, EVIDENCE_CONTENT_LIMIT, EvidenceGap, EvidenceSource, EvidenceStore, FileDigest,
    OpEvidence, keep_file,
};
use crate::rpc::{KeyedLocks, KeyedPermit};

/// How many read registrations the coordinator keeps at once (the least
/// recently registered go first).
const READ_CAPACITY: usize = 4096;
/// Above this size a registered read keeps only its version — a refusal
/// then names the change without a diff.
const READ_CONTENT_LIMIT: usize = 1024 * 1024;
/// How many write records the coordinator keeps: the recent history a
/// stale refusal and the evidence slice read.
const LOG_CAPACITY: usize = 2048;
/// How many known paths a command window re-checks when it closes — the
/// most recently used ones under the window's directories.
const WINDOW_KNOWN_CAP: usize = 512;

/// One executor that reads and writes files — the conversation, not the
/// run: a read registered in one Turn is still what the next Turn of the
/// same conversation has seen (its History holds the tool result), and the
/// version check is what tells whether the file moved since.
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum Writer {
    /// A main chat's Turns.
    Main { chat_id: String },
    /// A legacy subagent's child document.
    Subagent { chat_id: String, doc_id: String },
    /// A task's runs under a root chat.
    Task {
        root_chat_id: String,
        task_id: String,
    },
    /// The user in the built-in editor.
    Editor,
}

impl Writer {
    /// Who changed a file, in the terms a refusal and a record use.
    pub(crate) fn label(&self) -> String {
        match self {
            Writer::Main { chat_id } => format!("the main chat {chat_id}"),
            Writer::Subagent { doc_id, .. } => format!("subagent {doc_id}"),
            Writer::Task { task_id, .. } => format!("task {task_id}"),
            Writer::Editor => "the editor".into(),
        }
    }
}

/// What a path holds on disk: nothing, or a content hash. [`Self::Unseen`]
/// never describes the disk — it marks a before-side nobody captured (a
/// command window whose write set was not knowable ahead). `Present`'s
/// hash is the content's object id in the evidence store.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ContentVersion {
    Absent,
    Present { hash: String, len: u64 },
    Unseen,
}

/// The path's content version right now.
pub(crate) fn disk_version(path: &Path) -> ContentVersion {
    match std::fs::read(path) {
        Ok(bytes) => ContentVersion::Present {
            len: bytes.len() as u64,
            hash: hash(&bytes),
        },
        Err(_) => ContentVersion::Absent,
    }
}

/// A path's bytes while small enough to keep as evidence; `None` for a
/// missing path or a content past the limit.
fn captured(path: &Path) -> Option<Vec<u8>> {
    std::fs::read(path)
        .ok()
        .filter(|bytes| bytes.len() <= EVIDENCE_CONTENT_LIMIT)
}

pub(crate) fn hash(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Why a write was refused before anything moved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WriteRefusal {
    /// The file exists and this conversation never read it.
    ReadFirst { path: String },
    /// The file changed since this conversation read it — `diff` is the
    /// disk against what was read, when both are kept. `overlap` is the
    /// paragraph an overlapping change adds (task 22): the conflict it
    /// was recorded as and the choice the executor has.
    Stale {
        path: String,
        changed_by: Option<String>,
        diff: Option<String>,
        overlap: Option<String>,
    },
    /// A new file was created by someone else since this conversation saw
    /// it absent.
    CreatedMeanwhile { path: String, by: Option<String> },
}

impl fmt::Display for WriteRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteRefusal::ReadFirst { path } => write!(
                f,
                "{path} already exists and this conversation has not read it, so the write \
                 was refused: nothing was changed. Read the file first, then write it."
            ),
            WriteRefusal::Stale {
                path,
                changed_by,
                diff,
                overlap,
            } => {
                let by = changed_by
                    .as_deref()
                    .map(|by| format!(" (by {by})"))
                    .unwrap_or_else(|| " (outside this app)".into());
                write!(
                    f,
                    "{path} changed{by} since this conversation read it, so the write was \
                     refused: the newest bytes on disk are kept. Re-read the file and redo \
                     the change on the current content."
                )?;
                if let Some(overlap) = overlap {
                    write!(f, "\n\n{overlap}")?;
                }
                if let Some(diff) = diff {
                    write!(f, "\n\nThe change since the read:\n{diff}")?;
                }
                Ok(())
            }
            WriteRefusal::CreatedMeanwhile { path, by } => {
                let by = by
                    .as_deref()
                    .map(|by| format!(" by {by}"))
                    .unwrap_or_else(|| " outside this app".into());
                write!(
                    f,
                    "{path} was created{by} since this conversation last saw it absent, so \
                     the write was refused: the file on disk is kept. Read it, then decide \
                     how the two versions combine."
                )
            }
        }
    }
}

/// What one conversation saw when it last read a path.
#[derive(Clone, Debug)]
struct ReadRecord {
    version: ContentVersion,
    /// The bytes read, while small enough to diff against.
    content: Option<Vec<u8>>,
}

/// One landed write: who, where, and what changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WriteRecord {
    pub(crate) writer: Writer,
    /// The run or Turn that made the call — the evidence slice's `runId`.
    pub(crate) run_id: String,
    pub(crate) path: PathBuf,
    /// `write`, `edit`, `command`, or one of the editor's own (`save`,
    /// `save-as`, `rename`, `move`, `trash`, `create`).
    pub(crate) kind: &'static str,
    pub(crate) call: String,
    pub(crate) before: ContentVersion,
    pub(crate) after: ContentVersion,
    /// An editor save may become visible to a Turn snapshot before it returns.
    pub(crate) started_at: i64,
    /// The wall clock (UTC epoch milliseconds).
    pub(crate) at: i64,
}

/// The registrations the coordinator keeps, least recently registered first.
#[derive(Default)]
struct Reads {
    entries: HashMap<(Writer, PathBuf), ReadRecord>,
    total: usize,
    order: VecDeque<(Writer, PathBuf)>,
}

impl Reads {
    fn insert(&mut self, key: (Writer, PathBuf), record: ReadRecord) {
        if self.entries.insert(key.clone(), record).is_none() {
            self.total += 1;
        }
        self.order.retain(|held| held != &key);
        self.order.push_back(key);
        while self.total > READ_CAPACITY {
            let Some(evicted) = self.order.pop_front() else {
                break;
            };
            if self.entries.remove(&evicted).is_some() {
                self.total -= 1;
            }
        }
    }
}

/// One workspace directory's permit.
pub(crate) struct Workspace {
    /// The checkout root, or the canonical directory without Git.
    pub(crate) key: PathBuf,
    /// Shared for known-path writes, exclusive for a command window.
    permit: Arc<RwLock<()>>,
}

impl Workspace {
    /// The workspace's shared permit: held across a known-path write.
    pub(crate) async fn shared(&self) -> OwnedRwLockReadGuard<()> {
        Arc::clone(&self.permit).read_owned().await
    }

    /// The workspace's exclusive permit: held across a command window.
    pub(crate) async fn exclusive(&self) -> OwnedRwLockWriteGuard<()> {
        Arc::clone(&self.permit).write_owned().await
    }
}

/// Every workspace's permit, plus the path locks, the read
/// registrations, and the write records — kept here rather than per
/// workspace so a path has one lock and one history whichever directory is
/// registered around it.
#[derive(Default)]
pub(crate) struct WriteCoordinator {
    workspaces: Mutex<HashMap<PathBuf, Arc<Workspace>>>,
    /// One lock per canonical path.
    paths: KeyedLocks,
    reads: Mutex<Reads>,
    log: Mutex<VecDeque<WriteRecord>>,
    /// Per workspace directory: the conversations that have read or
    /// written under it — what makes a workspace shared.
    actors: Mutex<HashMap<PathBuf, HashSet<Writer>>>,
    /// Changes whose evidence could not be written (the store refused):
    /// named here so the failure is on record somewhere, and nothing can
    /// read the missing evidence as a pass.
    evidence_failures: Mutex<Vec<String>>,
    /// The open command windows, per workspace directory: who holds each
    /// one — what a lock that cannot get in names.
    holders: Mutex<HashMap<PathBuf, String>>,
}

static COORDINATOR: OnceLock<Arc<WriteCoordinator>> = OnceLock::new();

/// The engine's coordinator.
pub(crate) fn coordinator() -> Arc<WriteCoordinator> {
    Arc::clone(COORDINATOR.get_or_init(|| Arc::new(WriteCoordinator::default())))
}

impl WriteCoordinator {
    fn register(&self, key: PathBuf) -> Arc<Workspace> {
        Arc::clone(
            self.workspaces
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .entry(key.clone())
                .or_insert_with(|| {
                    Arc::new(Workspace {
                        key,
                        permit: Arc::new(RwLock::new(())),
                    })
                }),
        )
    }

    /// The chain protecting a path: the registered workspace directories
    /// containing `dir`, shallowest first — the last one owns the path.
    /// `root` is the environment's own directory (a checkout root, a
    /// space's path, the executor's cwd): registered when `dir` is under
    /// it, so the first write anywhere in a No Project folder makes that
    /// folder the workspace rather than the file's parent. A path with no
    /// registered directory above it makes its own directory one (engine
    /// temp files, dotfiles outside every folder).
    fn chain_of_dir(&self, root: &Path, dir: &Path) -> Vec<Arc<Workspace>> {
        let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        // A checkout owns its whole tree: one workspace at its root, plus
        // any registered ancestor workspace covering it so a command window
        // in a parent folder cannot run concurrently with a write in a
        // nested checkout.
        if let Some(checkout) = crate::git::checkout_root(&dir) {
            self.register(checkout.clone());
            let mut chain = {
                let workspaces = self
                    .workspaces
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                let mut chain = workspaces
                    .values()
                    .filter(|workspace| checkout.starts_with(&workspace.key))
                    .cloned()
                    .collect::<Vec<_>>();
                chain.sort_by_key(|workspace| workspace.key.clone());
                chain
            };
            chain.dedup_by_key(|workspace| workspace.key.clone());
            return chain;
        }
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        if dir.starts_with(&root) {
            self.register(root);
        }
        let mut chain = {
            let workspaces = self
                .workspaces
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let mut chain = workspaces
                .values()
                .filter(|workspace| dir.starts_with(&workspace.key))
                .cloned()
                .collect::<Vec<_>>();
            chain.sort_by_key(|workspace| workspace.key.clone());
            chain
        };
        if chain.is_empty() {
            chain.push(self.register(dir));
        }
        chain
    }

    /// The chain protecting a file path (a directory is its own dir).
    pub(crate) fn chain_of_path(&self, root: &Path, path: &Path) -> Vec<Arc<Workspace>> {
        let dir = if path.is_dir() {
            path.to_path_buf()
        } else {
            path.parent().unwrap_or(path).to_path_buf()
        };
        self.chain_of_dir(root, &dir)
    }

    /// The chain a command window in `cwd` must hold exclusively: the
    /// workspace of `cwd` itself and every registered directory below it
    /// (task 18 — a command's write set cannot be known ahead, so the
    /// whole tree under it is the window).
    pub(crate) fn window_chain(&self, cwd: &Path) -> Vec<Arc<Workspace>> {
        let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
        let target = crate::git::checkout_root(&cwd).unwrap_or(cwd);
        self.register(target.clone());
        let mut chain = {
            let workspaces = self
                .workspaces
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let mut chain = workspaces
                .values()
                .filter(|workspace| {
                    workspace.key.starts_with(&target) || target.starts_with(&workspace.key)
                })
                .cloned()
                .collect::<Vec<_>>();
            chain.sort_by_key(|workspace| workspace.key.clone());
            chain
        };
        chain.dedup_by_key(|workspace| workspace.key.clone());
        chain
    }

    /// The registered workspace directories — the coordinator's shape.
    #[cfg(test)]
    pub(crate) fn workspace_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = self
            .workspaces
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        dirs.sort();
        dirs
    }

    /// Whether some conversation other than `writer` has read or written
    /// anywhere in the chain.
    fn is_shared_with(&self, writer: &Writer, chain: &[Arc<Workspace>]) -> bool {
        let actors = self
            .actors
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        chain.iter().any(|workspace| {
            actors
                .get(&workspace.key)
                .is_some_and(|known| known.iter().any(|actor| actor != writer))
        })
    }

    /// The last writer to have landed a write on `path` other than
    /// `writer` — who a stale or a meanwhile-created file is attributed to.
    pub(crate) fn last_other_writer(&self, path: &Path, writer: &Writer) -> Option<WriteRecord> {
        self.log
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .rev()
            .find(|record| {
                record.path == path && record.writer != *writer && record.before != record.after
            })
            .cloned()
    }

    /// Decide a conversation's write on `path` under the path lock:
    /// `Ok` carries the before version the record keeps.
    fn admit(
        &self,
        writer: &Writer,
        path: &Path,
        chain: &[Arc<Workspace>],
    ) -> Result<ContentVersion, WriteRefusal> {
        let now = disk_version(path);
        let shown = path.display().to_string();
        let registered = self
            .reads
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entries
            .get(&(writer.clone(), path.to_path_buf()))
            .cloned();
        let last_other = || {
            self.last_other_writer(path, writer).map(|record| {
                (
                    record.writer.label(),
                    record.before == ContentVersion::Absent,
                )
            })
        };
        match (registered, &now) {
            // The version this conversation saw is the version on disk.
            (Some(read), _) if read.version == now => Ok(now),
            // Read as present, gone now: someone deleted it.
            (
                Some(ReadRecord {
                    version: ContentVersion::Present { .. },
                    ..
                }),
                ContentVersion::Absent,
            ) => Err(WriteRefusal::Stale {
                path: shown,
                changed_by: last_other().map(|(by, _)| by),
                diff: None,
                overlap: None,
            }),
            // Read, and moved since: the diff is the disk against the read.
            (Some(read), _) => {
                let diff = read
                    .content
                    .as_deref()
                    .zip(std::fs::read(path).ok())
                    .and_then(|(was, is)| {
                        let was = String::from_utf8(was.to_vec()).ok()?;
                        let is = String::from_utf8(is).ok()?;
                        Some(
                            holt_core::agent::harness::tools::edit_diff::generate_diff_string(
                                &was, &is, 3,
                            )
                            .0,
                        )
                    });
                Err(WriteRefusal::Stale {
                    path: shown,
                    changed_by: last_other().map(|(by, _)| by),
                    diff,
                    overlap: None,
                })
            }
            // Never read: a file that is still absent is a new file.
            (None, ContentVersion::Absent) => Ok(now),
            // Never read, but present, and another conversation created
            // it since: the new file this write meant to be is theirs now.
            (None, ContentVersion::Present { .. })
                if self.is_shared_with(writer, chain)
                    && last_other().is_some_and(|(_, created)| created) =>
            {
                Err(WriteRefusal::CreatedMeanwhile {
                    path: shown,
                    by: last_other().map(|(by, _)| by),
                })
            }
            // Never read, but present: in a shared workspace the
            // conversation reads it first; alone, the write is the tool's
            // ordinary one.
            (None, ContentVersion::Present { .. }) if !self.is_shared_with(writer, chain) => {
                Ok(now)
            }
            (None, ContentVersion::Present { .. }) => Err(WriteRefusal::ReadFirst { path: shown }),
            // The disk is never `Unseen`; the arm only completes the match.
            (None, ContentVersion::Unseen) => Ok(now),
        }
    }

    /// A landed write: the writer now holds the version it produced, and
    /// the record names it.
    // The record names each of these on its own: writer, run, path,
    // kind, call, before, and the workspaces the writer now counts under.
    #[allow(clippy::too_many_arguments)]
    fn settle(
        &self,
        writer: &Writer,
        run_id: &str,
        path: &Path,
        kind: &'static str,
        call: &str,
        before: ContentVersion,
        started_at: Option<i64>,
        chain: &[Arc<Workspace>],
    ) -> (WriteRecord, Option<Vec<u8>>) {
        // A single read supplies the registration and the evidence. The
        // caller still holds the path lock and the workspace permit.
        let bytes = std::fs::read(path).ok();
        let after =
            bytes
                .as_ref()
                .map_or(ContentVersion::Absent, |bytes| ContentVersion::Present {
                    hash: hash(bytes),
                    len: bytes.len() as u64,
                });
        let content = bytes
            .as_ref()
            .filter(|b| b.len() <= READ_CONTENT_LIMIT)
            .cloned();
        self.reads
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(
                (writer.clone(), path.to_path_buf()),
                ReadRecord {
                    version: after.clone(),
                    content,
                },
            );
        let mut log = self.log.lock().unwrap_or_else(|error| error.into_inner());
        let at = chrono::Utc::now().timestamp_millis();
        let record = WriteRecord {
            writer: writer.clone(),
            run_id: run_id.to_string(),
            path: path.to_path_buf(),
            kind,
            call: call.to_string(),
            before,
            after,
            started_at: started_at.unwrap_or(at),
            at,
        };
        log.push_back(record.clone());
        while log.len() > LOG_CAPACITY {
            log.pop_front();
        }
        drop(log);
        self.note_actor(writer, chain);
        (record, bytes.filter(|b| b.len() <= EVIDENCE_CONTENT_LIMIT))
    }

    fn note_actor(&self, writer: &Writer, chain: &[Arc<Workspace>]) {
        let mut actors = self
            .actors
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for workspace in chain {
            actors
                .entry(workspace.key.clone())
                .or_default()
                .insert(writer.clone());
        }
    }

    /// The versions of the paths conversations have read or wrote under
    /// `chain` — what a command window re-checks when it closes. The most
    /// recently used [`WINDOW_KNOWN_CAP`] paths; each is read once.
    fn known_versions(
        &self,
        chain: &[Arc<Workspace>],
    ) -> HashMap<PathBuf, (ContentVersion, Option<Vec<u8>>)> {
        let under = |path: &Path| {
            chain
                .iter()
                .any(|workspace| path.starts_with(&workspace.key))
        };
        let reads = self.reads.lock().unwrap_or_else(|error| error.into_inner());
        let log = self.log.lock().unwrap_or_else(|error| error.into_inner());
        let mut seen = HashSet::new();
        for path in reads
            .order
            .iter()
            .rev()
            .filter_map(|(_, path)| under(path).then_some(path))
            .chain(
                log.iter()
                    .rev()
                    .filter(|record| record.kind != "command-window")
                    .filter_map(|record| under(&record.path).then_some(&record.path)),
            )
        {
            if !seen.contains(path) {
                seen.insert(path.clone());
                if seen.len() == WINDOW_KNOWN_CAP {
                    break;
                }
            }
        }
        drop(reads);
        drop(log);
        seen.into_iter()
            .map(|path| {
                let state = (disk_version(&path), captured(&path));
                (path, state)
            })
            .collect()
    }

    /// A change whose evidence could not be written.
    fn note_evidence_failure(&self, failure: String) {
        let mut failures = self
            .evidence_failures
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        failures.push(failure);
        let excess = failures.len().saturating_sub(LOG_CAPACITY);
        failures.drain(..excess);
    }

    /// The changes whose evidence could not be written, oldest first.
    #[cfg(test)]
    pub(crate) fn evidence_failures(&self) -> Vec<String> {
        self.evidence_failures
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// A command window's close: the window itself, the paths it moved,
    /// and the writer's own registrations refreshed.
    fn settle_window(
        &self,
        writer: &Writer,
        run_id: &str,
        call: &str,
        chain: &[Arc<Workspace>],
        moved: Vec<(PathBuf, ContentVersion, ContentVersion)>,
    ) {
        let root = chain
            .first()
            .map(|workspace| workspace.key.clone())
            .unwrap_or_default();
        let now = chrono::Utc::now().timestamp_millis();
        let mut log = self.log.lock().unwrap_or_else(|error| error.into_inner());
        log.push_back(WriteRecord {
            writer: writer.clone(),
            run_id: run_id.to_string(),
            path: root,
            kind: "command-window",
            call: call.to_string(),
            before: ContentVersion::Unseen,
            after: ContentVersion::Unseen,
            started_at: now,
            at: now,
        });
        for (path, before, after) in &moved {
            log.push_back(WriteRecord {
                writer: writer.clone(),
                run_id: run_id.to_string(),
                path: path.clone(),
                kind: "command",
                call: call.to_string(),
                before: before.clone(),
                after: after.clone(),
                started_at: now,
                at: now,
            });
        }
        while log.len() > LOG_CAPACITY {
            log.pop_front();
        }
        drop(log);
        // The writer's own registrations follow its own command.
        let mut reads = self.reads.lock().unwrap_or_else(|error| error.into_inner());
        for (path, _, after) in moved {
            if reads.entries.contains_key(&(writer.clone(), path.clone())) {
                let content = match &after {
                    ContentVersion::Present { len, .. } if *len as usize <= READ_CONTENT_LIMIT => {
                        std::fs::read(&path).ok()
                    }
                    _ => None,
                };
                reads.insert(
                    (writer.clone(), path.clone()),
                    ReadRecord {
                        version: after.clone(),
                        content,
                    },
                );
            }
        }
    }

    /// The recent write records on `path`, oldest first.
    pub(crate) fn records_of(&self, path: &Path) -> Vec<WriteRecord> {
        self.log
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .filter(|record| record.path == path)
            .cloned()
            .collect()
    }

    /// The version `writer` last read `path` at, when it has.
    #[cfg(test)]
    pub(crate) fn read_version(&self, writer: &Writer, path: &Path) -> Option<ContentVersion> {
        self.reads
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entries
            .get(&(writer.clone(), path.to_path_buf()))
            .map(|record| record.version.clone())
    }

    /// The content `writer` last read `path` as, while it was small
    /// enough to keep — what a stale write is read against (task 22).
    pub(crate) fn read_content(&self, writer: &Writer, path: &Path) -> Option<Vec<u8>> {
        self.reads
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entries
            .get(&(writer.clone(), path.to_path_buf()))
            .and_then(|record| record.content.clone())
    }

    /// The built-in editor's own write — a save, a save-as, a rename, a
    /// move, a trash, a create: the same shared permits and path locks a
    /// tool's write takes, so an editor save never interleaves with a
    /// landing write, and the same records name it (the editor keeps its
    /// own version check: [`crate::files::save_file`]'s conflict status is
    /// what the user sees). `paths` are the entries the operation changes
    /// — both sides of a rename or a move.
    pub(crate) async fn editor_write<T>(
        &self,
        data_dir: &Path,
        root: &Path,
        paths: &[PathBuf],
        kind: &'static str,
        operation: impl std::future::Future<Output = T>,
    ) -> T {
        if paths.is_empty() {
            return operation.await;
        }
        let chain = self.chain_of_paths(root, paths);
        let _shared = hold_shared(&chain).await;
        let mut sorted = paths.to_vec();
        sorted.sort();
        sorted.dedup();
        let _locks = hold_paths(&self.paths, &sorted).await;
        let (result, records) = self
            .write_locked(&Writer::Editor, "editor", &sorted, kind, &chain, operation)
            .await;
        for record in records {
            if record.before != record.after
                && let Err(error) = super::cross_writes::record_editor_change(
                    data_dir,
                    &record.path,
                    record.started_at,
                    record.at,
                )
            {
                tracing::warn!(%error, path = %record.path.display(), "could not persist editor write for undo");
            }
        }
        result
    }

    /// The write of an operation whose locks the caller already holds — a
    /// conflict's ruling, which checked the disk under them (task 22): the
    /// operation, then a record per path. The caller holds the shared
    /// permits of `chain` and the path locks of `paths` across the call.
    pub(crate) async fn write_locked<T>(
        &self,
        writer: &Writer,
        run_id: &str,
        paths: &[PathBuf],
        kind: &'static str,
        chain: &[Arc<Workspace>],
        operation: impl std::future::Future<Output = T>,
    ) -> (T, Vec<WriteRecord>) {
        let before = paths
            .iter()
            .map(|path| disk_version(path))
            .collect::<Vec<_>>();
        let started_at = chrono::Utc::now().timestamp_millis();
        let result = operation.await;
        let records = paths
            .iter()
            .zip(before)
            .map(|(path, before)| {
                self.settle(
                    writer,
                    run_id,
                    path,
                    kind,
                    kind,
                    before,
                    Some(started_at),
                    chain,
                )
                .0
            })
            .collect();
        (result, records)
    }

    /// The workspaces protecting `paths`, shallowest first — the chain of
    /// each path's directory, merged, for an operation that writes many
    /// paths at once.
    pub(crate) fn chain_of_paths(&self, root: &Path, paths: &[PathBuf]) -> Vec<Arc<Workspace>> {
        let mut chain = paths
            .iter()
            .flat_map(|path| self.chain_of_path(root, path))
            .collect::<Vec<_>>();
        chain.sort_by_key(|workspace| workspace.key.clone());
        chain.dedup_by_key(|workspace| workspace.key.clone());
        chain
    }

    /// The locks an undo — a Turn restore, a rewind — or a conflict's
    /// ruling (task 22) holds from its last check of the disk to the end
    /// of its file writes: the shared permits of every path's workspace
    /// and the path locks, in the order every writer takes them. `Err`
    /// names who holds a command window when the permits do not free up
    /// within `wait`.
    pub(crate) async fn hold_undo(
        &self,
        root: &Path,
        paths: &[PathBuf],
        wait: std::time::Duration,
    ) -> Result<
        (
            Vec<OwnedRwLockReadGuard<()>>,
            Vec<KeyedPermit<'_>>,
            Vec<Arc<Workspace>>,
        ),
        Vec<String>,
    > {
        let chain = self.chain_of_paths(root, paths);
        let shared = match tokio::time::timeout(wait, hold_shared(&chain)).await {
            Ok(shared) => shared,
            Err(_) => {
                let holders = paths
                    .iter()
                    .flat_map(|path| self.window_holders(path))
                    .collect::<Vec<_>>();
                let mut holders = if holders.is_empty() {
                    vec!["another conversation".to_owned()]
                } else {
                    holders
                };
                holders.sort();
                holders.dedup();
                return Err(holders);
            }
        };
        let locks = hold_paths(&self.paths, paths).await;
        Ok((shared, locks, chain))
    }

    /// Record an undo's writes: one record per path, under the conversation
    /// whose work went back.
    pub(crate) fn settle_undo(
        &self,
        writer: &Writer,
        run_id: &str,
        kind: &'static str,
        before: &[(PathBuf, ContentVersion)],
        chain: &[Arc<Workspace>],
    ) {
        for (path, before) in before {
            self.settle(
                writer,
                run_id,
                path,
                kind,
                kind,
                before.clone(),
                None,
                chain,
            );
        }
    }

    /// Who holds an exclusive window over a workspace containing `dir`
    /// right now — what a rewind that cannot get in names.
    pub(crate) fn window_holders(&self, dir: &Path) -> Vec<String> {
        let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        let holders = self
            .holders
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut names = holders
            .iter()
            .filter(|(key, _)| key.starts_with(&dir) || dir.starts_with(key))
            .map(|(_, name)| name.clone())
            .collect::<Vec<_>>();
        names.sort();
        names.dedup();
        names
    }

    /// Note `writer` as holding the windows over `chain`; the note leaves
    /// with the returned guard.
    fn note_window(self: &Arc<Self>, chain: &[Arc<Workspace>], writer: &Writer) -> WindowNote {
        {
            let mut holders = self
                .holders
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            for workspace in chain {
                let _ = holders.insert(workspace.key.clone(), writer.label());
            }
        }
        WindowNote {
            coordinator: Arc::clone(self),
            keys: chain
                .iter()
                .map(|workspace| workspace.key.clone())
                .collect(),
        }
    }
}

/// A command window's claim on its workspaces' holder notes: dropped with
/// the window, the notes go with it.
pub(crate) struct WindowNote {
    coordinator: Arc<WriteCoordinator>,
    keys: Vec<PathBuf>,
}

impl Drop for WindowNote {
    fn drop(&mut self) {
        let mut holders = self
            .coordinator
            .holders
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for key in &self.keys {
            holders.remove(key);
        }
    }
}

/// Every workspace's shared permit, shallowest first — the order every
/// known-path write and every command window takes them in.
async fn hold_shared(chain: &[Arc<Workspace>]) -> Vec<OwnedRwLockReadGuard<()>> {
    let mut held = Vec::with_capacity(chain.len());
    for workspace in chain {
        held.push(workspace.shared().await);
    }
    held
}

/// The path locks for `paths`, taken in sorted order so two writers naming
/// the same pair never take them opposite ways round.
async fn hold_paths<'a>(locks: &'a KeyedLocks, paths: &[PathBuf]) -> Vec<KeyedPermit<'a>> {
    let mut keys = paths
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>();
    keys.sort();
    keys.dedup();
    let mut held = Vec::with_capacity(keys.len());
    for key in keys {
        held.push(locks.hold(&key).await);
    }
    held
}

/// What a guard reports when its executor starts or stops waiting for a
/// command window: `Some(path)` names the workspace directory waited on,
/// `None` says the wait is over. The task system maps it onto the record
/// (`waiting for a file`), so the wait has a visible reason.
pub(crate) type WaitHook = Arc<dyn Fn(Option<&str>) + Send + Sync>;

/// One executor's handle on the coordinator: what the tools hold.
pub(crate) struct WriteGuard {
    coordinator: Arc<WriteCoordinator>,
    writer: Writer,
    /// The run's identity on every record (a Turn's entry id, a task
    /// run's id) — the evidence slice keys by it.
    run_id: String,
    /// The executor's own working directory — the workspace root for a
    /// path under it when there is no checkout.
    cwd: PathBuf,
    wait_hook: Option<WaitHook>,
    /// The root chat's evidence store: every landing change is recorded
    /// here under its source (task 19).
    evidence: Option<Arc<EvidenceStore>>,
    /// The live turn's handle for waiting on the user (task 21): what a
    /// write frozen on a conflict parks through (task 22). `None` for a
    /// main chat's Turn, a child's, or a runtime opened outside a turn —
    /// a conflict then refuses the write instead of parking it.
    user_wait: Option<Arc<UserWait>>,
    /// The root chat's conflict ledger (task 22). `None` without a root
    /// to record under: the version check then answers alone.
    conflicts: Option<Arc<RootConflicts>>,
}

/// What one pass of [`WriteGuard::write_intent`] ended in.
enum Step<T> {
    Landed(Result<T, String>),
    /// A conflict holds the write: it parks until the user rules.
    Frozen((Box<Conflict>, FrozenWrite)),
}

/// A file's content as text; `None` for a missing file or binary bytes.
fn read_text(path: &Path) -> Option<String> {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
}

impl WriteGuard {
    /// A guard on the engine's coordinator, recording its changes in
    /// `evidence` — the root chat's store — and its conflicts in the
    /// root's ledger.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn global(
        writer: Writer,
        run_id: impl Into<String>,
        cwd: &Path,
        wait_hook: Option<WaitHook>,
        evidence: Option<Arc<EvidenceStore>>,
        user_wait: Option<Arc<UserWait>>,
        conflicts: Option<Arc<RootConflicts>>,
    ) -> Arc<Self> {
        Self::build(
            coordinator(),
            writer,
            run_id,
            cwd,
            wait_hook,
            evidence,
            user_wait,
            conflicts,
        )
    }

    #[cfg(test)]
    pub(crate) fn with(
        coordinator: Arc<WriteCoordinator>,
        writer: Writer,
        run_id: impl Into<String>,
        cwd: &Path,
        wait_hook: Option<WaitHook>,
    ) -> Arc<Self> {
        Self::build(
            coordinator,
            writer,
            run_id,
            cwd,
            wait_hook,
            None,
            None,
            None,
        )
    }

    /// A guard whose changes are evidenced in `evidence` (the tests'
    /// entry; the engine's guards come from [`Self::global`]).
    #[cfg(test)]
    pub(crate) fn with_evidence(
        coordinator: Arc<WriteCoordinator>,
        writer: Writer,
        run_id: impl Into<String>,
        cwd: &Path,
        evidence: Arc<EvidenceStore>,
    ) -> Arc<Self> {
        Self::build(
            coordinator,
            writer,
            run_id,
            cwd,
            None,
            Some(evidence),
            None,
            None,
        )
    }

    /// A guard whose conflicts go to `conflicts` — the tests' entry for
    /// the conflict slice (task 22).
    #[cfg(test)]
    pub(crate) fn with_conflicts(
        coordinator: Arc<WriteCoordinator>,
        writer: Writer,
        run_id: impl Into<String>,
        cwd: &Path,
        evidence: Arc<EvidenceStore>,
        conflicts: Arc<RootConflicts>,
    ) -> Arc<Self> {
        Self::build(
            coordinator,
            writer,
            run_id,
            cwd,
            None,
            Some(evidence),
            None,
            Some(conflicts),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build(
        coordinator: Arc<WriteCoordinator>,
        writer: Writer,
        run_id: impl Into<String>,
        cwd: &Path,
        wait_hook: Option<WaitHook>,
        evidence: Option<Arc<EvidenceStore>>,
        user_wait: Option<Arc<UserWait>>,
        conflicts: Option<Arc<RootConflicts>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            coordinator,
            writer,
            run_id: run_id.into(),
            cwd: cwd.to_path_buf(),
            wait_hook,
            evidence,
            user_wait,
            conflicts,
        })
    }

    /// Open a command window over `cwd`'s workspace (task 18): the
    /// exclusive permits of the whole tree under it, held until the
    /// returned window is dropped. A window that must wait reports the
    /// wait and clears it when it opens — unless the wait itself is
    /// dropped (a cancelled, still-queued command), which holds nothing.
    pub(crate) async fn open_command_window(&self, cwd: &Path) -> CommandWindow {
        let chain = self.coordinator.window_chain(cwd);
        let held = match try_hold_exclusive(&chain) {
            Some(held) => held,
            None => {
                let root = chain
                    .first()
                    .map(|workspace| workspace.key.display().to_string());
                self.report_wait(root.as_deref());
                // Clear the wait status even if the waiting future is cancelled.
                let clear = WaitClear(self);
                let held = hold_exclusive(&chain).await;
                drop(clear);
                held
            }
        };
        self.coordinator.note_actor(&self.writer, &chain);
        let note = self.coordinator.note_window(&chain, &self.writer);
        let known = self.coordinator.known_versions(&chain);
        CommandWindow {
            coordinator: Arc::clone(&self.coordinator),
            writer: self.writer.clone(),
            run_id: self.run_id.clone(),
            chain,
            _exclusive: held,
            _note: note,
            known,
            evidence: self.evidence.clone(),
        }
    }

    fn report_wait(&self, waiting: Option<&str>) {
        if let Some(hook) = &self.wait_hook {
            hook(waiting);
        }
    }
}

struct WaitClear<'a>(&'a WriteGuard);

impl Drop for WaitClear<'_> {
    fn drop(&mut self) {
        self.0.report_wait(None);
    }
}

/// Every workspace's exclusive permit, shallowest first — the order every
/// known-path write and every command window takes them in.
fn try_hold_exclusive(chain: &[Arc<Workspace>]) -> Option<Vec<OwnedRwLockWriteGuard<()>>> {
    let mut held = Vec::with_capacity(chain.len());
    for workspace in chain {
        match Arc::clone(&workspace.permit).try_write_owned() {
            Ok(guard) => held.push(guard),
            Err(_) => return None,
        }
    }
    Some(held)
}

async fn hold_exclusive(chain: &[Arc<Workspace>]) -> Vec<OwnedRwLockWriteGuard<()>> {
    let mut held = Vec::with_capacity(chain.len());
    for workspace in chain {
        held.push(workspace.exclusive().await);
    }
    held
}

/// One open command window: the exclusive permits of its tree, released
/// when it drops — on every exit, a cancelled or failed call included.
/// [`Self::record`] closes it deliberately, keeping what it changed.
pub(crate) struct CommandWindow {
    coordinator: Arc<WriteCoordinator>,
    writer: Writer,
    run_id: String,
    chain: Vec<Arc<Workspace>>,
    _exclusive: Vec<OwnedRwLockWriteGuard<()>>,
    _note: WindowNote,
    /// What the known paths held when the window opened, with its bytes
    /// while small enough to keep.
    known: HashMap<PathBuf, (ContentVersion, Option<Vec<u8>>)>,
    evidence: Option<Arc<EvidenceStore>>,
}

/// The largest command output an evidence record keeps.
const OUTPUT_LIMIT: usize = 64 * 1024;

impl CommandWindow {
    /// The window is over: record it, the known paths it moved (a failed
    /// command's partial writes included), refresh the writer's own
    /// registrations, and keep the command's evidence — the command, its
    /// exit status, its output, and the file versions it ran against.
    /// Dropping the window without this releases the permits and records
    /// nothing. The permits go first: the evidence is written outside the
    /// window.
    pub(crate) fn record(self, call: &str, outcome: &CommandOutcome) {
        let Self {
            coordinator,
            writer,
            run_id,
            chain,
            _exclusive,
            _note,
            known,
            evidence,
        } = self;
        let mut paths = known.iter().collect::<Vec<_>>();
        paths.sort_by_key(|(left, _)| *left);
        let has_evidence = evidence.is_some();
        // Capture closing versions, bytes, and mixed-write status before
        // releasing the exclusive permits so no writer can interleave
        // between command completion and the recorded after-state.
        let snapshots = paths
            .into_iter()
            .map(|(path, (before, before_bytes))| {
                let after = disk_version(path);
                let moved = after != *before;
                let after_bytes = if moved && has_evidence {
                    captured(path)
                } else {
                    None
                };
                (path, before, before_bytes, after, moved, after_bytes)
            })
            .collect::<Vec<_>>();
        let moved = snapshots
            .iter()
            .filter(|(_, _, _, _, moved, _)| *moved)
            .map(|(path, before, _, after, _, _)| {
                ((*path).clone(), (*before).clone(), after.clone())
            })
            .collect::<Vec<_>>();
        coordinator.settle_window(&writer, &run_id, call, &chain, moved);
        let Some(store) = evidence else {
            drop(_exclusive);
            drop(_note);
            return;
        };
        let file_versions = snapshots
            .iter()
            .map(|(path, _, _, after, _, _)| FileDigest {
                path: (*path).clone(),
                version: after.clone(),
            })
            .collect::<Vec<_>>();
        let changed = snapshots
            .into_iter()
            .filter(|(_, _, _, _, moved, _)| *moved)
            .map(|(path, before, before_bytes, after, _, after_bytes)| {
                let is_mixed = coordinator
                    .records_of(path)
                    .iter()
                    .any(|entry| entry.writer != writer);
                (
                    path.clone(),
                    before.clone(),
                    before_bytes.clone(),
                    after,
                    after_bytes,
                    is_mixed,
                )
            })
            .collect::<Vec<_>>();
        drop(_exclusive);
        drop(_note);
        let mut gaps = Vec::new();
        let mut mixed = Vec::new();
        let mut record = OpEvidence::new(
            EvidenceSource::from_writer(&writer, &run_id),
            call,
            "command",
        );
        for (path, before, before_bytes, after, after_bytes, is_mixed) in changed {
            // The path carries another conversation's changes too: the
            // file is co-owned, and its whole diff cannot be credited to
            // (or reverted for) one side.
            if is_mixed {
                mixed.push(path.clone());
            }
            keep_file(
                &store,
                &mut record,
                &path,
                (before, before_bytes),
                (after, after_bytes),
            );
        }
        if !mixed.is_empty() {
            gaps.push(EvidenceGap::MixedWrites { paths: mixed });
        }
        if outcome.truncated {
            gaps.push(EvidenceGap::TruncatedOutput);
        }
        let mut output = outcome.output.clone();
        if output.len() > OUTPUT_LIMIT {
            gaps.push(EvidenceGap::TruncatedOutput);
            let mut end = OUTPUT_LIMIT;
            while !output.is_char_boundary(end) {
                end -= 1;
            }
            output.truncate(end);
        }
        let output = store.put(output.as_bytes()).ok();
        record.gaps.append(&mut gaps);
        record.command = Some(crate::orchestration::evidence::CommandEvidence {
            command: outcome.command.clone(),
            exit_code: outcome.exit_code,
            output,
            file_versions,
        });
        if let Err(error) = store.record(&record) {
            tracing::warn!(
                target: "holt::orchestration",
                %error,
                command = %outcome.command,
                "a command's evidence could not be recorded"
            );
            coordinator.note_evidence_failure(format!("{} {call}: {error}", writer.label()));
        }
    }
}

impl WriteGuard {
    /// One read of `path`: held under the path lock, so the version
    /// registered is exactly the content the read returned. A failed read
    /// registers nothing. Reads take no workspace permit — they stay open
    /// while a command window holds the workspace.
    pub(crate) async fn read<T>(
        &self,
        path: &Path,
        operation: impl std::future::Future<Output = Result<T, String>>,
    ) -> Result<T, String> {
        let Ok(landing) = crate::tools::resolve_landing(path) else {
            return operation.await;
        };
        let chain = self.coordinator.chain_of_path(&self.cwd, &landing);
        let _lock = self
            .coordinator
            .paths
            .hold(&landing.display().to_string())
            .await;
        let result = operation.await;
        if result.is_ok() {
            let version = disk_version(&landing);
            let content = match &version {
                ContentVersion::Present { len, .. } if *len as usize <= READ_CONTENT_LIMIT => {
                    std::fs::read(&landing).ok()
                }
                _ => None,
            };
            self.coordinator
                .reads
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .insert(
                    (self.writer.clone(), landing.clone()),
                    ReadRecord { version, content },
                );
            self.coordinator.note_actor(&self.writer, &chain);
        }
        result
    }

    /// One known-path write (`write`, `edit`) with no intent to judge:
    /// [`Self::write_intent`] with nothing to classify and nothing that
    /// can freeze it. The tests' entry; every engine write carries an
    /// intent.
    #[cfg(test)]
    pub(crate) async fn write<T>(
        &self,
        path: &Path,
        kind: &'static str,
        call: &str,
        operation: impl std::future::Future<Output = Result<T, String>>,
    ) -> Result<T, String> {
        self.write_intent(path, kind, call, None, None, operation)
            .await
    }

    /// One known-path write that says what it means to change
    /// (dynamic-orchestration task 22): shared permits, path lock, the
    /// version check, the operation, the record — and around the check,
    /// the conflict slice.
    ///
    /// A stale write whose change lands on lines another side changed
    /// since the read is recorded as a conflict and refused with the
    /// record named (nothing moves). A fresh write that still walks into
    /// an undecided conflict of this writer is FROZEN: every permit and
    /// lock is given back, the task parks on the conflict through its
    /// [`UserWait`] — or, with no wait to park on, the write is refused —
    /// and it lands only when the user rules to apply it, on the content
    /// re-checked then. Nothing waits on the user inside the guard.
    pub(crate) async fn write_intent<T>(
        &self,
        path: &Path,
        kind: &'static str,
        call: &str,
        intent: Option<&Intent>,
        cancel: Option<&CancellationToken>,
        operation: impl std::future::Future<Output = Result<T, String>>,
    ) -> Result<T, String> {
        let Ok(landing) = crate::tools::resolve_landing(path) else {
            return operation.await;
        };
        let chain = self.coordinator.chain_of_path(&self.cwd, &landing);
        let mut frozen: Option<FrozenWrite> = None;
        // The operation runs once, on the pass that lands.
        let mut operation = Some(operation);
        // Set once the user ruled to apply this write: the record no
        // longer holds it, and it lands like any admitted write.
        let mut ruled = false;
        loop {
            let step = {
                let _shared = hold_shared(&chain).await;
                let _lock = self
                    .coordinator
                    .paths
                    .hold(&landing.display().to_string())
                    .await;
                let before = match self.coordinator.admit(&self.writer, &landing, &chain) {
                    Ok(before) => before,
                    Err(refusal) => {
                        // Judged on the snapshot the lock gives; the
                        // reading and the recording run outside it.
                        let snapshot = (
                            self.coordinator.read_content(&self.writer, &landing),
                            captured(&landing),
                        );
                        drop(_lock);
                        drop(_shared);
                        return Err(self.explain(&landing, refusal, intent, snapshot));
                    }
                };
                let held = if ruled {
                    None
                } else {
                    self.held(&landing, intent, &before)?
                };
                match held {
                    Some(parked) => Step::Frozen(parked),
                    None => {
                        let before_content = captured(&landing);
                        let result = operation
                            .take()
                            .expect("the operation runs once, on the pass that lands")
                            .await;
                        if result.is_ok() {
                            let (record, content) = self.coordinator.settle(
                                &self.writer,
                                &self.run_id,
                                &landing,
                                kind,
                                call,
                                before,
                                None,
                                &chain,
                            );
                            self.record_evidence(
                                call,
                                kind,
                                &landing,
                                (record.before, before_content),
                                (record.after, content),
                            );
                        }
                        Step::Landed(result)
                    }
                }
            };
            match step {
                Step::Landed(result) => {
                    if let Some(frozen) = frozen.take() {
                        frozen.finish(result.is_ok());
                    }
                    return result;
                }
                Step::Frozen((held, parked)) => {
                    let conflict = *held;
                    let Some(wait) = &self.user_wait else {
                        return Err(frozen_refusal(&conflict));
                    };
                    frozen = Some(parked);
                    // The record names the wait, and the run's slots go
                    // back for it; every lock and permit is already gone.
                    wait.enter(TaskWaitReason::Conflict);
                    let resolution = self
                        .conflicts
                        .as_ref()
                        .map(|ledger| ledger.wait_decided(&conflict.id, cancel));
                    let resolution = match resolution {
                        Some(waiting) => waiting.await.ok(),
                        None => None,
                    };
                    // Slots first, the run waits its turn like any other —
                    // then the record returns to running. A turn that was
                    // stopped meanwhile refuses the resume: nothing lands.
                    if wait.leave().await.is_err() {
                        return Err("Operation aborted".to_owned());
                    }
                    let Some(resolution) = resolution else {
                        return Err("Operation aborted".to_owned());
                    };
                    if let Some(message) = resolution_refusal(&conflict, &resolution) {
                        if let Some(frozen) = frozen.take() {
                            frozen.finish(false);
                        }
                        return Err(message);
                    }
                    ruled = true;
                }
            }
        }
    }

    /// The conflict a fresh write of `intent` meets (task 22): the
    /// refusal of a change a ruling already turned down, or the undecided
    /// conflict the write is frozen on. `None` when nothing in the ledger
    /// holds it — no ledger, no intent, a file that is not text, or lines
    /// no record disputes.
    fn held(
        &self,
        landing: &Path,
        intent: Option<&Intent>,
        before: &ContentVersion,
    ) -> Result<Option<(Box<Conflict>, FrozenWrite)>, String> {
        let (Some(ledger), Some(intent)) = (&self.conflicts, intent) else {
            return Ok(None);
        };
        let Some(disk) = read_text(landing) else {
            return Ok(None);
        };
        let attempt = Attempt {
            writer: self.writer.clone(),
            run_id: self.run_id.clone(),
            path: landing.to_path_buf(),
            root: self.cwd.clone(),
            intent: intent.clone(),
            disk,
        };
        match ledger.block(&attempt, before) {
            Some(Block::Refused(message)) => Err(message),
            Some(Block::Frozen { conflict, frozen }) => Ok(Some((conflict, frozen))),
            None => Ok(None),
        }
    }

    /// A refused write's message: the refusal's own words, and — when the
    /// change since the read falls on lines this write means to change —
    /// the conflict it is recorded as (task 22). The read and the disk
    /// are the snapshot taken under the lock.
    fn explain(
        &self,
        landing: &Path,
        refusal: WriteRefusal,
        intent: Option<&Intent>,
        snapshot: (Option<Vec<u8>>, Option<Vec<u8>>),
    ) -> String {
        let (Some(ledger), Some(intent)) = (&self.conflicts, intent) else {
            return refusal.to_string();
        };
        let WriteRefusal::Stale {
            path,
            changed_by,
            diff,
            ..
        } = refusal
        else {
            return refusal.to_string();
        };
        let (Some(read), Some(disk)) = snapshot else {
            return WriteRefusal::Stale {
                path,
                changed_by,
                diff,
                overlap: None,
            }
            .to_string();
        };
        let (Ok(read), Ok(disk)) = (String::from_utf8(read), String::from_utf8(disk)) else {
            return WriteRefusal::Stale {
                path,
                changed_by,
                diff,
                overlap: None,
            }
            .to_string();
        };
        let Some(Classification::Overlapping { region }) = classify(&read, &disk, intent) else {
            return WriteRefusal::Stale {
                path,
                changed_by,
                diff,
                overlap: None,
            }
            .to_string();
        };
        // The side on disk: the last other writer, when the file still
        // stands as that write left it.
        let on_disk = ContentVersion::Present {
            hash: hash(disk.as_bytes()),
            len: disk.len() as u64,
        };
        let theirs = self
            .coordinator
            .last_other_writer(landing, &self.writer)
            .filter(|record| record.after == on_disk)
            .map(|record| Side {
                writer: record.writer,
                run_id: Some(record.run_id),
                change: their_change(&read, &disk, region),
            });
        let attempt = Attempt {
            writer: self.writer.clone(),
            run_id: self.run_id.clone(),
            path: landing.to_path_buf(),
            root: self.cwd.clone(),
            intent: intent.clone(),
            disk,
        };
        let conflict = ledger.record_overlap(&attempt, region, &read, theirs);
        WriteRefusal::Stale {
            path,
            changed_by,
            diff,
            overlap: Some(overlap_paragraph(&conflict)),
        }
        .to_string()
    }

    /// The change's evidence (task 19): both sides and their diff go into
    /// the store first, then the reference. A store that refuses leaves
    /// the failure on the coordinator's record — the missing evidence can
    /// never read as a pass.
    fn record_evidence(
        &self,
        call: &str,
        tool: &str,
        path: &Path,
        before: (ContentVersion, Option<Vec<u8>>),
        after: (ContentVersion, Option<Vec<u8>>),
    ) {
        let Some(store) = &self.evidence else {
            return;
        };
        let mut evidence = OpEvidence::new(
            EvidenceSource::from_writer(&self.writer, &self.run_id),
            call,
            tool,
        );
        keep_file(store, &mut evidence, path, before, after);
        if let Err(error) = store.record(&evidence) {
            tracing::warn!(
                target: "holt::orchestration",
                %error,
                path = %path.display(),
                "a change's evidence could not be recorded"
            );
            self.coordinator.note_evidence_failure(format!(
                "{} {call} {}: {error}",
                self.writer.label(),
                path.display()
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh coordinator over a scratch directory — the workspace of
    /// every guard the test makes.
    struct Scratch {
        _dir: tempfile::TempDir,
        coordinator: Arc<WriteCoordinator>,
        root: PathBuf,
    }

    impl Scratch {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("a scratch directory");
            let root = dir
                .path()
                .canonicalize()
                .expect("the canonical scratch path");
            Self {
                _dir: dir,
                coordinator: Arc::new(WriteCoordinator::default()),
                root,
            }
        }

        fn path(&self, name: &str) -> PathBuf {
            self.root.join(name)
        }

        /// A main chat's guard working in the scratch directory.
        fn chat(&self, name: &str) -> Arc<WriteGuard> {
            self.guard(Writer::Main {
                chat_id: name.into(),
            })
        }

        /// A task's guard working in the scratch directory.
        fn task(&self, name: &str) -> Arc<WriteGuard> {
            self.guard(Writer::Task {
                root_chat_id: "chat-a".into(),
                task_id: name.into(),
            })
        }

        fn guard(&self, writer: Writer) -> Arc<WriteGuard> {
            let run = writer.label();
            WriteGuard::with(Arc::clone(&self.coordinator), writer, run, &self.root, None)
        }
    }

    async fn read(guard: &WriteGuard, path: &Path) -> Result<String, String> {
        guard
            .read(path, async {
                std::fs::read_to_string(path).map_err(|error| error.to_string())
            })
            .await
    }

    async fn put(
        guard: &WriteGuard,
        path: &Path,
        text: &str,
        kind: &'static str,
        call: &str,
    ) -> Result<(), String> {
        guard
            .write(path, kind, call, async {
                std::fs::write(path, text).map_err(|error| error.to_string())
            })
            .await
    }

    /// An edit made the way the edit tool makes one: from the disk's
    /// current content, under the write's own lock.
    async fn edit_on_disk(
        guard: &WriteGuard,
        path: &Path,
        from: &str,
        to: &str,
        call: &str,
    ) -> Result<(), String> {
        guard
            .write(path, "edit", call, async {
                let text = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
                std::fs::write(path, text.replace(from, to)).map_err(|error| error.to_string())
            })
            .await
    }

    fn disk(path: &Path) -> String {
        std::fs::read_to_string(path).expect("the file reads back")
    }

    const ORIGINAL: &str = "alpha\nbeta\ngamma\n";

    /// AC-05: two environments edit different segments of one file from
    /// the same old version — the later one is refused with the diff,
    /// re-reads, redoes its change on the new content, and both segments
    /// survive.
    #[tokio::test]
    async fn orchestration_path_guard_two_environments_editing_different_segments_keep_both() {
        let scratch = Scratch::new();
        let file = scratch.path("settings.rs");
        std::fs::write(&file, ORIGINAL).unwrap();
        let chat = scratch.chat("chat-a");
        let task = scratch.task("task-b");
        assert_eq!(read(&chat, &file).await.unwrap(), ORIGINAL);
        assert_eq!(read(&task, &file).await.unwrap(), ORIGINAL);

        // The task edits its segment on what it read.
        edit_on_disk(&task, &file, "beta", "BETA", "call-1")
            .await
            .unwrap();
        assert_eq!(disk(&file), "alpha\nBETA\ngamma\n");

        // The main chat edits ITS segment from the version it read — the
        // file moved since, so the write is refused before anything moves,
        // naming who changed it and showing the change.
        let stale = put(&chat, &file, "ALPHA\nbeta\ngamma\n", "edit", "call-2").await;
        let Err(message) = &stale else {
            panic!("a stale write must be refused: {stale:?}");
        };
        assert!(
            message.contains("changed (by task task-b) since this conversation read it"),
            "{message}"
        );
        assert!(
            message.contains("-2 beta"),
            "the diff names the change: {message}"
        );
        assert!(message.contains("+2 BETA"), "{message}");
        assert_eq!(
            disk(&file),
            "alpha\nBETA\ngamma\n",
            "the newest bytes are kept"
        );

        // Re-read, redo on the current content: both segments stand.
        assert_eq!(read(&chat, &file).await.unwrap(), "alpha\nBETA\ngamma\n");
        edit_on_disk(&chat, &file, "alpha", "ALPHA", "call-3")
            .await
            .unwrap();
        assert_eq!(disk(&file), "ALPHA\nBETA\ngamma\n");

        // The record names every landing write in order.
        let records = scratch.coordinator.records_of(&file);
        assert_eq!(
            records
                .iter()
                .map(|record| (record.writer.label(), record.kind, record.call.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("task task-b".into(), "edit", "call-1"),
                ("the main chat chat-a".into(), "edit", "call-3"),
            ],
            "the refused write left no record"
        );
        assert_eq!(records[0].run_id, "task task-b");
        assert!(records.iter().all(|record| record.at > 0));
    }

    /// AC-05: an edit made outside the app — an external editor, a
    /// background process — takes no lock, and the version check still
    /// refuses a write built on what was read before it; the newest bytes
    /// win and the refusal says the change came from outside.
    #[tokio::test]
    async fn orchestration_path_guard_an_external_change_is_never_overwritten() {
        let scratch = Scratch::new();
        let file = scratch.path("notes.md");
        std::fs::write(&file, "first draft\n").unwrap();
        let chat = scratch.chat("chat-a");
        read(&chat, &file).await.unwrap();

        std::fs::write(&file, "first draft, edited elsewhere\n").unwrap();
        let refused = put(&chat, &file, "first draft, rewritten\n", "write", "call-9").await;
        let Err(message) = &refused else {
            panic!("a write over an external change must be refused: {refused:?}");
        };
        assert!(
            message.contains("changed (outside this app) since this conversation read it"),
            "{message}"
        );
        assert!(
            message.contains("+1 first draft, edited elsewhere"),
            "{message}"
        );
        assert_eq!(disk(&file), "first draft, edited elsewhere\n");

        // A deletion is a change too: a write that would recreate the file
        // is refused the same way.
        assert_eq!(
            read(&chat, &file).await.unwrap(),
            "first draft, edited elsewhere\n"
        );
        std::fs::remove_file(&file).unwrap();
        let refused = put(&chat, &file, "recreated\n", "write", "call-10").await;
        let Err(message) = &refused else {
            panic!("a write over a deletion must be refused: {refused:?}");
        };
        assert!(
            message.contains("since this conversation read it")
                && message.contains("outside this app"),
            "{message}"
        );
        assert!(
            std::fs::symlink_metadata(&file).is_err(),
            "nothing was recreated"
        );
    }

    /// AC-05: two different files enter the write window together — one
    /// environment's write in progress holds nothing the other's needs.
    #[tokio::test]
    async fn orchestration_path_guard_different_files_enter_the_write_window_together() {
        let scratch = Scratch::new();
        let left = scratch.path("left.rs");
        let right = scratch.path("right.rs");
        std::fs::write(&left, "l\n").unwrap();
        std::fs::write(&right, "r\n").unwrap();
        let chat = scratch.chat("chat-a");
        let task = scratch.task("task-b");
        read(&chat, &left).await.unwrap();
        read(&task, &right).await.unwrap();

        // The main chat's write parks INSIDE its window (the lock is
        // held) until the test releases it.
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let (parked, parked_rx) = tokio::sync::oneshot::channel::<()>();
        let writer = Arc::clone(&chat);
        let path = left.clone();
        let in_window = tokio::spawn(async move {
            writer
                .write(&path, "write", "call-1", async {
                    parked.send(()).ok();
                    released.await.ok();
                    std::fs::write(&path, "L\n").map_err(|error| error.to_string())
                })
                .await
        });
        parked_rx.await.unwrap();

        // The task's write on ANOTHER file completes while the first is
        // still inside its window.
        let other = tokio::spawn({
            let writer = Arc::clone(&task);
            let path = right.clone();
            async move {
                writer
                    .write(&path, "write", "call-2", async {
                        std::fs::write(&path, "R\n").map_err(|error| error.to_string())
                    })
                    .await
            }
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), other)
            .await
            .expect("a different file is not blocked by a write in progress")
            .unwrap()
            .unwrap();
        assert!(!in_window.is_finished(), "the first write is still open");
        assert_eq!(disk(&right), "R\n");

        release.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), in_window)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(disk(&left), "L\n");
    }

    /// AC-05: aliases of one file — a `..` spelling, a symlinked folder,
    /// an absolute path against a relative one — are one key: a read
    /// through one is the version a write through another is checked
    /// against.
    #[tokio::test]
    async fn orchestration_path_guard_path_aliases_are_one_key() {
        let scratch = Scratch::new();
        let folder = scratch.path("src");
        std::fs::create_dir(&folder).unwrap();
        let file = folder.join("main.rs");
        std::fs::write(&file, ORIGINAL).unwrap();
        let chat = scratch.chat("chat-a");
        let task = scratch.task("task-b");

        // Read through one spelling, write through another: the `..`
        // spelling and the absolute one land on the same canonical path.
        let dotted = folder.join("..").join("src").join("main.rs");
        assert_eq!(read(&chat, &dotted).await.unwrap(), ORIGINAL);
        assert_eq!(read(&task, &file).await.unwrap(), ORIGINAL);
        edit_on_disk(&task, &dotted, "beta", "BETA", "call-1")
            .await
            .unwrap();
        let refused = put(&chat, &file, "stale\n", "write", "call-2").await;
        let Err(message) = &refused else {
            panic!("the alias must see the same change: {refused:?}");
        };
        assert!(message.contains("changed (by task task-b)"), "{message}");

        // A symlinked folder is the same file again.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&folder, scratch.path("link")).unwrap();
            let via_link = scratch.path("link").join("main.rs");
            assert_eq!(
                read(&chat, &via_link).await.unwrap(),
                "alpha\nBETA\ngamma\n"
            );
            edit_on_disk(&task, &file, "alpha", "ALPHA", "call-3")
                .await
                .unwrap();
            let refused = put(&chat, &via_link, "stale\n", "write", "call-4").await;
            let Err(message) = &refused else {
                panic!("a write through a symlink must meet the same guard: {refused:?}");
            };
            assert!(message.contains("changed (by task task-b)"), "{message}");
            assert_eq!(disk(&file), "ALPHA\nBETA\ngamma\n");
        }
    }

    /// AC-05: two environments create the same new file at once — the
    /// first one's file stands and the second is refused with who created
    /// it, so a blind overwrite never replaces it.
    #[tokio::test]
    async fn orchestration_path_guard_a_concurrent_creation_keeps_the_first_file() {
        let scratch = Scratch::new();
        let file = scratch.path("new-module.rs");
        let chat = scratch.chat("chat-a");
        let task = scratch.task("task-b");
        put(&task, &file, "from the task\n", "write", "call-1")
            .await
            .unwrap();

        let refused = put(&chat, &file, "from the main chat\n", "write", "call-2").await;
        let Err(message) = &refused else {
            panic!("a second creation must be refused: {refused:?}");
        };
        assert!(
            message.contains("was created by task task-b since this conversation"),
            "{message}"
        );
        assert_eq!(disk(&file), "from the task\n");

        // The same task may overwrite its own file — it holds the version
        // it produced.
        put(&task, &file, "from the task, revised\n", "write", "call-3")
            .await
            .unwrap();
        assert_eq!(disk(&file), "from the task, revised\n");
    }

    /// AC-05 (No Project): without Git the workspace is the canonical
    /// directory itself, and a checkout is its root for every folder in
    /// it.
    #[tokio::test]
    async fn orchestration_path_guard_a_checkout_is_one_workspace_and_a_plain_folder_is_its_own() {
        // A plain folder: the environment's directory is the workspace.
        let plain = Scratch::new();
        let chat = plain.chat("chat-a");
        read(&chat, &plain.path("readme.md")).await.unwrap_err();
        std::fs::create_dir_all(plain.path("nested/deep")).unwrap();
        std::fs::write(plain.path("nested/deep/file.txt"), ORIGINAL).unwrap();
        read(&chat, &plain.path("nested/deep/file.txt"))
            .await
            .unwrap();
        assert_eq!(
            plain.coordinator.workspace_dirs(),
            vec![plain.root.clone()],
            "one workspace at the folder, whatever depth the file sits at"
        );
        let chain = plain
            .coordinator
            .chain_of_path(&plain.root, &plain.path("nested/deep/file.txt"));
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].key, plain.root);

        // A checkout: its root is the workspace for every folder inside,
        // however the executor's cwd is spelled.
        let checkout = Scratch::new();
        crate::git::init_test_repo(&checkout.root);
        std::fs::create_dir_all(checkout.path("crates/app/src")).unwrap();
        std::fs::write(checkout.path("crates/app/src/main.rs"), ORIGINAL).unwrap();
        let at_root = WriteGuard::with(
            Arc::clone(&checkout.coordinator),
            Writer::Main {
                chat_id: "chat-a".into(),
            },
            "run",
            &checkout.root,
            None,
        );
        let deep = checkout.path("crates/app/src");
        let in_subfolder = WriteGuard::with(
            Arc::clone(&checkout.coordinator),
            Writer::Task {
                root_chat_id: "chat-a".into(),
                task_id: "task-b".into(),
            },
            "run",
            &deep,
            None,
        );
        read(&at_root, &checkout.path("crates/app/src/main.rs"))
            .await
            .unwrap();
        read(&in_subfolder, &checkout.path("crates/app/src/main.rs"))
            .await
            .unwrap();
        assert_eq!(
            checkout.coordinator.workspace_dirs(),
            vec![checkout.root.clone()],
            "the checkout root is the one workspace"
        );
        edit_on_disk(
            &in_subfolder,
            &checkout.path("crates/app/src/main.rs"),
            "beta",
            "BETA",
            "c1",
        )
        .await
        .unwrap();
        let refused = put(
            &at_root,
            &checkout.path("crates/app/src/main.rs"),
            "stale\n",
            "write",
            "c2",
        )
        .await;
        let Err(message) = &refused else {
            panic!("two environments of one checkout share the guard: {refused:?}");
        };
        assert!(message.contains("changed (by task task-b)"), "{message}");
    }

    /// AC-05: waiting holds no lock — a conversation that has read a file
    /// and is waiting (for an approval, for its model) blocks nobody, and
    /// its later write still meets the version check.
    #[tokio::test]
    async fn orchestration_path_guard_waiting_for_an_approval_holds_no_lock() {
        let scratch = Scratch::new();
        let file = scratch.path("gated.rs");
        std::fs::write(&file, ORIGINAL).unwrap();
        let chat = scratch.chat("chat-a");
        let task = scratch.task("task-b");
        read(&chat, &file).await.unwrap();
        read(&task, &file).await.unwrap();

        // The main chat has read and is now waiting for its approval: the
        // task's write on the same file goes straight through.
        let started = std::time::Instant::now();
        edit_on_disk(&task, &file, "beta", "BETA", "call-1")
            .await
            .unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "a waiting conversation blocks no writer"
        );

        // The main chat's approval arrives and its write runs: stale, and
        // refused — the lock it takes then is the first it ever held.
        let refused = put(&chat, &file, "alpha\nbeta\nGAMMA\n", "write", "call-2").await;
        let Err(message) = &refused else {
            panic!("a write approved on a stale read must be refused: {refused:?}");
        };
        assert!(message.contains("changed (by task task-b)"), "{message}");
        assert_eq!(disk(&file), "alpha\nBETA\ngamma\n");
    }

    /// The built-in editor's save takes the same locks: it waits for a
    /// landing tool write on the file and never interleaves with it, and
    /// the same records name it.
    #[tokio::test]
    async fn orchestration_path_guard_an_editor_save_shares_the_write_window() {
        let scratch = Scratch::new();
        let file = scratch.path("edited.rs");
        std::fs::write(&file, ORIGINAL).unwrap();
        let chat = scratch.chat("chat-a");
        read(&chat, &file).await.unwrap();

        // The tool write parks inside its window.
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let (parked, parked_rx) = tokio::sync::oneshot::channel::<()>();
        let writer = Arc::clone(&chat);
        let path = file.clone();
        let in_window = tokio::spawn(async move {
            writer
                .write(&path, "write", "call-1", async {
                    parked.send(()).ok();
                    released.await.ok();
                    std::fs::write(&path, "ALPHA\nbeta\ngamma\n").map_err(|error| error.to_string())
                })
                .await
        });
        parked_rx.await.unwrap();

        // The editor's save on the same file waits for that window.
        let coordinator = Arc::clone(&scratch.coordinator);
        let (saved, mut saved_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn({
            let path = file.clone();
            let root = scratch.root.clone();
            async move {
                let paths = [path.clone()];
                coordinator
                    .editor_write(&root, &root, &paths, "save", async {
                        std::fs::write(&path, "from the editor\n").unwrap();
                    })
                    .await;
                saved.send(()).ok();
            }
        });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(80), &mut saved_rx)
                .await
                .is_err(),
            "an editor save on the same file waits for the landing write"
        );
        assert_eq!(
            disk(&file),
            ORIGINAL,
            "nothing landed while the window was open"
        );

        release.send(()).unwrap();
        in_window.await.unwrap().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), &mut saved_rx)
            .await
            .expect("the editor's save landed once the window closed")
            .unwrap();
        assert_eq!(disk(&file), "from the editor\n");
        let records = scratch.coordinator.records_of(&file);
        assert_eq!(records[1].writer, Writer::Editor);
        assert_eq!(records[1].kind, "save");
        assert_eq!(
            records[1].before, records[0].after,
            "it saw the write that preceded it"
        );

        // The task's read is now stale against the editor's save: the
        // editor counts as a writer too.
        let refused = put(&chat, &file, "stale\n", "write", "call-2").await;
        let Err(message) = &refused else {
            panic!("the editor's save must make an older read stale: {refused:?}");
        };
        assert!(message.contains("changed (by the editor)"), "{message}");
    }

    /// A conversation alone in its workspace keeps the write tool's
    /// ordinary behavior on a file it never read; where another
    /// conversation has worked, the same write asks for a read first.
    #[tokio::test]
    async fn orchestration_path_guard_an_unread_file_needs_a_read_only_where_the_workspace_is_shared()
     {
        // Alone: the ordinary write.
        let alone = Scratch::new();
        let file = alone.path("owned.rs");
        std::fs::write(&file, ORIGINAL).unwrap();
        let chat = alone.chat("chat-a");
        put(&chat, &file, "rewritten blind\n", "write", "call-1")
            .await
            .unwrap();
        assert_eq!(disk(&file), "rewritten blind\n");

        // Shared: another conversation has worked in this workspace, so a
        // blind overwrite of an unread file is refused until it is read.
        let shared = Scratch::new();
        let file = shared.path("shared.rs");
        std::fs::write(&file, ORIGINAL).unwrap();
        let chat = shared.chat("chat-a");
        let task = shared.task("task-b");
        std::fs::write(shared.path("elsewhere.txt"), "x\n").unwrap();
        read(&task, &shared.path("elsewhere.txt")).await.unwrap();
        let refused = put(&chat, &file, "rewritten blind\n", "write", "call-2").await;
        let Err(message) = &refused else {
            panic!("a blind overwrite in a shared workspace must be refused: {refused:?}");
        };
        assert!(
            message.contains("this conversation has not read it"),
            "{message}"
        );
        assert_eq!(disk(&file), ORIGINAL);
        read(&chat, &file).await.unwrap();
        put(&chat, &file, "rewritten after a read\n", "write", "call-3")
            .await
            .unwrap();
        assert_eq!(disk(&file), "rewritten after a read\n");
    }

    // ------------------------------------------------------------------
    // Task 18 (AC-05, AC-07): the command window — bash and external
    // tools whose write set cannot be known ahead hold the workspace's
    // exclusive permit for the call.
    // ------------------------------------------------------------------

    /// Open a command window on `scratch`'s root and hold it until the
    /// returned handle is dropped.
    fn open_window(scratch: &Scratch, guard: &Arc<WriteGuard>) -> CommandWindow {
        futures::FutureExt::now_or_never(async { guard.open_command_window(&scratch.root).await })
            .expect("a free workspace opens its window at once")
    }

    async fn write_text(guard: &WriteGuard, path: &Path, text: &str) -> Result<(), String> {
        guard
            .write(path, "write", "call", async {
                std::fs::write(path, text).map_err(|error| error.to_string())
            })
            .await
    }

    /// Task 20: an open window is on record by its holder's name — what an
    /// undo that cannot get in names — for the whole workspace it covers,
    /// and the record leaves with the window.
    #[tokio::test]
    async fn orchestration_command_guard_an_open_window_names_its_holder_until_it_closes() {
        let scratch = Scratch::new();
        let task = scratch.task("task-b");
        let window = open_window(&scratch, &task);
        assert_eq!(
            scratch.coordinator.window_holders(&scratch.root),
            vec!["task task-b".to_owned()]
        );
        assert_eq!(
            scratch
                .coordinator
                .window_holders(&scratch.path("nested/dir")),
            vec!["task task-b".to_owned()],
            "a directory under the workspace is covered too"
        );
        drop(window);
        assert!(scratch.coordinator.window_holders(&scratch.root).is_empty());
    }

    /// AC-05: while a command window holds one workspace, a known-path
    /// write there waits for it; reads on the same file and writes in
    /// another workspace go straight through.
    #[tokio::test]
    async fn orchestration_command_guard_a_same_workspace_write_waits_while_reads_and_other_workspaces_continue()
     {
        let scratch = Scratch::new();
        let file = scratch.path("a.rs");
        std::fs::write(&file, ORIGINAL).unwrap();
        let chat = scratch.chat("chat-a");
        let task = scratch.task("task-b");
        read(&chat, &file).await.unwrap();

        let elsewhere = Scratch::new();
        let other = elsewhere.path("b.rs");
        std::fs::write(&other, ORIGINAL).unwrap();
        let other_chat = elsewhere.chat("chat-c");
        read(&other_chat, &other).await.unwrap();

        // The task's command holds the workspace.
        let window = open_window(&scratch, &task);
        assert_eq!(
            scratch
                .coordinator
                .records_of(&scratch.root)
                .iter()
                .filter(|record| record.kind == "command-window")
                .count(),
            0,
            "an open window records nothing yet"
        );

        // A write on the held workspace waits.
        let writer = Arc::clone(&chat);
        let path = file.clone();
        let waiting = tokio::spawn(async move { write_text(&writer, &path, "waiting\n").await });
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        assert!(!waiting.is_finished(), "the write waits for the window");
        assert_eq!(disk(&file), ORIGINAL, "nothing landed under the window");

        // A read of the same file stays open, and so does a write in
        // another workspace.
        assert_eq!(read(&chat, &file).await.unwrap(), ORIGINAL);
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            write_text(&other_chat, &other, "elsewhere\n"),
        )
        .await
        .expect("another workspace's write is not blocked")
        .unwrap();

        // The window closes: the waiting write lands.
        drop(window);
        tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
            .await
            .expect("the write proceeds once the window closes")
            .unwrap()
            .unwrap();
        assert_eq!(disk(&file), "waiting\n");
    }

    /// AC-07: cancelling a command — one still queued behind another
    /// window, or one running inside its own — releases the permit on
    /// every exit; nothing it held outlives it.
    #[tokio::test]
    async fn orchestration_command_guard_cancelling_a_queued_or_running_command_releases_the_permit()
     {
        let scratch = Scratch::new();
        let file = scratch.path("a.rs");
        std::fs::write(&file, ORIGINAL).unwrap();
        let chat = scratch.chat("chat-a");
        read(&chat, &file).await.unwrap();
        let task = scratch.task("task-b");

        // A running command is cancelled mid-flight: its task is aborted
        // while it holds the window.
        let (parked, parked_rx) = tokio::sync::oneshot::channel::<()>();
        let running = {
            let guard = Arc::clone(&task);
            let root = scratch.root.clone();
            tokio::spawn(async move {
                let window = guard.open_command_window(&root).await;
                parked.send(()).ok();
                // The command runs until it is cancelled.
                futures::future::pending::<()>().await;
                drop(window);
            })
        };
        parked_rx.await.unwrap();
        let blocked = tokio::spawn({
            let writer = Arc::clone(&chat);
            let path = file.clone();
            async move { write_text(&writer, &path, "after the cancel\n").await }
        });
        tokio::task::yield_now().await;
        assert!(
            !blocked.is_finished(),
            "the running command's window holds the write"
        );
        running.abort();
        let _ = running.await;
        tokio::time::timeout(std::time::Duration::from_secs(5), blocked)
            .await
            .expect("an aborted command releases its window")
            .unwrap()
            .unwrap();

        // A queued command is cancelled while it waits for another window.
        let held = open_window(&scratch, &task);
        let queued = {
            let guard = Arc::clone(&task);
            let root = scratch.root.clone();
            tokio::spawn(async move {
                guard
                    .open_command_window(&root)
                    .await
                    .record("late", &CommandOutcome::default())
            })
        };
        tokio::task::yield_now().await;
        assert!(
            !queued.is_finished(),
            "a second window queues behind the first"
        );
        queued.abort();
        let _ = queued.await;
        drop(held);
        let next = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            chat.open_command_window(&scratch.root),
        )
        .await
        .expect("the cancelled waiter left nothing held");
        drop(next);
        write_text(&chat, &file, "free again\n").await.unwrap();
        assert_eq!(disk(&file), "free again\n");
        assert!(
            scratch
                .coordinator
                .records_of(&scratch.root)
                .iter()
                .all(|record| record.call != "late"),
            "a cancelled command records no window"
        );
    }

    /// AC-07: a command that failed after writing keeps its partial writes
    /// in the record — the writer's own reads follow its own command,
    /// every other conversation's read stands stale and names it.
    #[tokio::test]
    async fn orchestration_command_guard_a_failed_command_keeps_its_partial_writes_in_the_record() {
        let scratch = Scratch::new();
        let file = scratch.path("gen.rs");
        let fresh = scratch.path("made-by-command.rs");
        std::fs::write(&file, ORIGINAL).unwrap();
        let chat = scratch.chat("chat-a");
        let task = scratch.task("task-b");
        read(&chat, &file).await.unwrap();
        read(&task, &file).await.unwrap();
        let before = disk_version(&file);
        assert!(matches!(before, ContentVersion::Present { .. }));

        // The command changes one known file, creates one nobody has read,
        // and then fails.
        let window = chat.open_command_window(&scratch.root).await;
        std::fs::write(&file, "alpha\nBETA\ngamma\n").unwrap();
        std::fs::write(&fresh, "generated\n").unwrap();
        let failed: Result<(), String> = Err("exit code 1".into());
        window.record("call-7", &CommandOutcome::default());
        assert!(failed.is_err());

        let records = scratch.coordinator.records_of(&file);
        assert_eq!(
            records
                .iter()
                .map(|record| (record.kind, record.call.as_str()))
                .collect::<Vec<_>>(),
            vec![("command", "call-7")],
            "the failed command's write is on record"
        );
        assert_eq!(records[0].before, before);
        assert_eq!(records[0].after, disk_version(&file));
        assert_eq!(
            records[0].writer,
            Writer::Main {
                chat_id: "chat-a".into(),
            }
        );
        let windows = scratch.coordinator.records_of(&scratch.root);
        assert_eq!(
            windows.iter().map(|record| record.kind).collect::<Vec<_>>(),
            vec!["command-window"],
            "the window itself is on record"
        );
        assert_eq!(windows[0].before, ContentVersion::Unseen);
        assert!(
            scratch.coordinator.records_of(&fresh).is_empty(),
            "a path nobody had read has no trustworthy before side — a stated gap, not a guess"
        );

        // The writer's own registration followed its command: it goes on
        // editing without a re-read; the other conversation's did not.
        let chat_writer = Writer::Main {
            chat_id: "chat-a".into(),
        };
        let task_writer = Writer::Task {
            root_chat_id: "chat-a".into(),
            task_id: "task-b".into(),
        };
        assert_eq!(
            scratch.coordinator.read_version(&chat_writer, &file),
            Some(disk_version(&file))
        );
        assert_eq!(
            scratch.coordinator.read_version(&task_writer, &file),
            Some(before.clone())
        );
        edit_on_disk(&chat, &file, "gamma", "GAMMA", "call-8")
            .await
            .unwrap();
        // The other conversation's read is stale, and the refusal names
        // the command's writer.
        let refused = put(&task, &file, "stale\n", "write", "call-9").await;
        let Err(message) = &refused else {
            panic!("another conversation's read must stand stale: {refused:?}");
        };
        assert!(
            message.contains("changed (by the main chat chat-a)"),
            "{message}"
        );
        assert_eq!(disk(&file), "alpha\nBETA\nGAMMA\n");
    }

    /// A task that has to wait for a window is shown waiting on the file
    /// guard, and shown running again when the window opens; a window that
    /// opens at once reports nothing.
    #[tokio::test]
    async fn orchestration_command_guard_a_task_waiting_for_a_window_is_shown_waiting_for_the_file()
    {
        let scratch = Scratch::new();
        let reports: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let task = {
            let reports = Arc::clone(&reports);
            WriteGuard::with(
                Arc::clone(&scratch.coordinator),
                Writer::Task {
                    root_chat_id: "chat-a".into(),
                    task_id: "task-b".into(),
                },
                "run-1",
                &scratch.root,
                Some(Arc::new(move |waiting: Option<&str>| {
                    reports.lock().unwrap().push(waiting.map(str::to_owned));
                })),
            )
        };
        let chat = scratch.chat("chat-a");

        // Free workspace: no wait is reported.
        chat.open_command_window(&scratch.root)
            .await
            .record("c1", &CommandOutcome::default());
        assert!(reports.lock().unwrap().is_empty(), "no wait, no report");

        // Held workspace: the wait is reported with the directory, then
        // cleared when the window opens.
        let held = open_window(&scratch, &chat);
        let waiting = {
            let guard = Arc::clone(&task);
            let root = scratch.root.clone();
            tokio::spawn(async move { guard.open_command_window(&root).await })
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while reports.lock().unwrap().is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "the wait was never reported"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(
            reports.lock().unwrap().as_slice(),
            &[Some(scratch.root.display().to_string())]
        );
        assert!(!waiting.is_finished(), "the task still waits");
        drop(held);
        let _window = tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
            .await
            .expect("the window opens")
            .unwrap();
        assert_eq!(
            reports.lock().unwrap().as_slice(),
            &[Some(scratch.root.display().to_string()), None,],
            "the wait clears when the window opens"
        );
    }

    #[tokio::test]
    async fn orchestration_command_guard_record_stores_closing_file_versions() {
        let scratch = Scratch::new();
        let data = tempfile::tempdir().unwrap();
        let data_dir = data.path().canonicalize().unwrap();
        let store = Arc::new(EvidenceStore::open(&data_dir, "chat-a").unwrap());
        let file = scratch.path("generated.rs");
        std::fs::write(&file, "before\n").unwrap();
        let task = WriteGuard::with_evidence(
            Arc::clone(&scratch.coordinator),
            Writer::Task {
                root_chat_id: "chat-a".into(),
                task_id: "task-b".into(),
            },
            "run-1",
            &scratch.root,
            Arc::clone(&store),
        );
        read(&task, &file).await.unwrap();

        let window = task.open_command_window(&scratch.root).await;
        std::fs::write(&file, "after\n").unwrap();
        window.record(
            "call-1",
            &CommandOutcome {
                command: "bash test".into(),
                exit_code: Some(0),
                output: "ok\n".into(),
                truncated: false,
            },
        );
        let ops = store.ops("task-task-b");
        assert_eq!(ops.len(), 1);
        assert_eq!(
            ops[0].command.as_ref().unwrap().file_versions,
            vec![FileDigest {
                path: file.clone(),
                version: disk_version(&file),
            }]
        );
        assert_eq!(
            ops[0].verdict_now(),
            crate::orchestration::evidence::Verdict::Passed
        );
    }

    #[tokio::test]
    async fn orchestration_command_guard_nested_checkout_shares_parent_window() {
        let scratch = Scratch::new();
        let repo = scratch.path("nested-repo");
        std::fs::create_dir_all(&repo).unwrap();
        crate::git::init_test_repo(&repo);
        let file = repo.join("lib.rs");
        std::fs::write(&file, ORIGINAL).unwrap();
        let parent_chat = scratch.chat("chat-parent");
        let repo_task = WriteGuard::with(
            Arc::clone(&scratch.coordinator),
            Writer::Task {
                root_chat_id: "chat-parent".into(),
                task_id: "task-nested".into(),
            },
            "run-1",
            &repo,
            None,
        );

        read(&repo_task, &file).await.unwrap();
        let window = open_window(&scratch, &parent_chat);
        let chain = scratch.coordinator.chain_of_path(&repo, &file);
        assert_eq!(
            chain
                .iter()
                .map(|workspace| workspace.key.clone())
                .collect::<Vec<_>>(),
            vec![scratch.root.clone(), repo.clone()]
        );
        let waiting = tokio::spawn({
            let guard = Arc::clone(&repo_task);
            let path = file.clone();
            async move { write_text(&guard, &path, "updated\n").await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        assert!(
            !waiting.is_finished(),
            "nested checkout write must wait on parent command window"
        );
        drop(window);
        tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
            .await
            .expect("write resumes after parent window drops")
            .unwrap()
            .unwrap();
        assert_eq!(disk(&file), "updated\n");
    }

    #[tokio::test]
    async fn orchestration_command_guard_known_versions_keeps_most_recent_paths() {
        let scratch = Scratch::new();
        let chat = scratch.chat("chat-a");
        let oldest = scratch.path("a-000.txt");
        let newest = scratch.path("z-latest.txt");
        for index in 0..WINDOW_KNOWN_CAP {
            let path = scratch.path(&format!("a-{index:03}.txt"));
            std::fs::write(&path, "x\n").unwrap();
            read(&chat, &path).await.unwrap();
        }
        std::fs::write(&newest, "latest\n").unwrap();
        read(&chat, &newest).await.unwrap();

        let chain = scratch.coordinator.window_chain(&scratch.root);
        let known = scratch.coordinator.known_versions(&chain);
        assert_eq!(known.len(), WINDOW_KNOWN_CAP);
        assert!(known.contains_key(&newest));
        assert!(!known.contains_key(&oldest));
    }

    #[tokio::test]
    async fn orchestration_command_guard_cancelled_wait_clears_file_wait_reason() {
        let scratch = Scratch::new();
        let reports: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let task = {
            let reports = Arc::clone(&reports);
            WriteGuard::with(
                Arc::clone(&scratch.coordinator),
                Writer::Task {
                    root_chat_id: "chat-a".into(),
                    task_id: "task-b".into(),
                },
                "run-1",
                &scratch.root,
                Some(Arc::new(move |waiting: Option<&str>| {
                    reports.lock().unwrap().push(waiting.map(str::to_owned));
                })),
            )
        };
        let chat = scratch.chat("chat-a");
        let held = open_window(&scratch, &chat);
        let waiting = tokio::spawn({
            let guard = Arc::clone(&task);
            let root = scratch.root.clone();
            async move { guard.open_command_window(&root).await }
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while reports.lock().unwrap().is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "the wait was never reported"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        waiting.abort();
        let _ = waiting.await;
        assert_eq!(
            reports.lock().unwrap().as_slice(),
            &[Some(scratch.root.display().to_string()), None]
        );
        drop(held);
    }

    #[tokio::test]
    async fn orchestration_path_guard_last_other_writer_skips_no_op_writes() {
        let scratch = Scratch::new();
        let file = scratch.path("same.txt");
        std::fs::write(&file, "same\n").unwrap();
        let chat = scratch.chat("chat-a");
        let task = scratch.task("task-b");
        read(&chat, &file).await.unwrap();
        read(&task, &file).await.unwrap();

        put(&chat, &file, "changed\n", "write", "call-1")
            .await
            .unwrap();
        read(&task, &file).await.unwrap();
        put(&task, &file, "changed\n", "write", "call-2")
            .await
            .unwrap();

        let observer = Writer::Task {
            root_chat_id: "chat-a".into(),
            task_id: "task-c".into(),
        };
        let last = scratch
            .coordinator
            .last_other_writer(&file, &observer)
            .expect("real write is returned");
        assert_eq!(
            last.writer,
            Writer::Main {
                chat_id: "chat-a".into(),
            }
        );
        assert_eq!(last.call, "call-1");
    }
}
