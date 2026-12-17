//! Per-operation change and test evidence (dynamic-orchestration task 19,
//! §3.6 pt 4 — REQ-05/09; AC-05, AC-10, AC-11): what a task (and, with
//! its source marked, a main chat or a legacy child) actually changed,
//! bound to the task, the run, and the call, with the before and after
//! content digests, the paths, and a diff anyone can re-verify — in a Git
//! checkout or in a plain folder, where nothing else keeps one.
//!
//! How it holds:
//!
//! - **Captured under the write guard.** A known-path write keeps its
//!   before and after bytes inside the path lock ([`super::writes`]); a
//!   command window keeps the versions of every path a conversation had
//!   read or wrote under it when it opened, and what they hold when it
//!   closes. So each operation's evidence is that operation's — never a
//!   whole-run diff credited to one side.
//! - **Objects first, references second.** Content and diffs go into a
//!   content-addressed object store (`objects/<sha256>`); the evidence
//!   document (`<owner>.json`) carries only digests and object ids and is
//!   committed atomically after them. A list never carries a body.
//! - **A test's verdict is earned.** A command's record keeps the command,
//!   its exit status, its captured output, and the file versions it ran
//!   against. It reads `Passed` only on a clean exit with an attributed
//!   source, a complete capture, no gap, and files that are still at the
//!   versions it ran against. A failed command is `Failed`; a truncated
//!   capture, a path with no trustworthy before side, a window another
//!   conversation also wrote in, an unattributed source, a test gone
//!   stale, or an evidence write that failed is `Unverified` — never a
//!   pass.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use super::writes::{ContentVersion, Writer, disk_version};

/// The largest content or output an evidence record keeps in full; above
/// it the record states the truncation instead of pretending.
pub(crate) const EVIDENCE_CONTENT_LIMIT: usize = 64 * 1024;
/// How many operations one owner's document keeps.
const OPS_LIMIT: usize = 4096;

/// Who made a change — the conversation, the run, and the call's owner.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EvidenceSource {
    pub(crate) root_chat_id: Option<String>,
    pub(crate) task_id: Option<String>,
    /// The task run or Turn that made the call.
    pub(crate) run_id: Option<String>,
    /// A legacy subagent's child document.
    pub(crate) child_doc_id: Option<String>,
}

impl EvidenceSource {
    pub(crate) fn from_writer(writer: &Writer, run_id: &str) -> Self {
        let run_id = (!run_id.is_empty()).then(|| run_id.to_owned());
        match writer {
            Writer::Main { chat_id } => Self {
                root_chat_id: Some(chat_id.clone()),
                task_id: None,
                run_id,
                child_doc_id: None,
            },
            Writer::Subagent { chat_id, doc_id } => Self {
                root_chat_id: Some(chat_id.clone()),
                task_id: None,
                run_id,
                child_doc_id: Some(doc_id.clone()),
            },
            Writer::Task {
                root_chat_id,
                task_id,
            } => Self {
                root_chat_id: Some(root_chat_id.clone()),
                task_id: Some(task_id.clone()),
                run_id,
                child_doc_id: None,
            },
            Writer::Editor => Self {
                root_chat_id: None,
                task_id: None,
                run_id,
                child_doc_id: None,
            },
        }
    }

    /// Whether the source names a conversation AND the run that made the
    /// change. An unattributed source is a gap.
    pub(crate) fn is_attributed(&self) -> bool {
        self.run_id.is_some() && (self.task_id.is_some() || self.root_chat_id.is_some())
    }

    /// The evidence document this source's operations belong to.
    pub(crate) fn owner(&self) -> String {
        if let Some(task_id) = &self.task_id {
            return format!("task-{task_id}");
        }
        if let Some(doc_id) = &self.child_doc_id {
            return format!("child-{doc_id}");
        }
        "main".to_owned()
    }
}

/// One path's content digest at a moment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FileDigest {
    pub(crate) path: PathBuf,
    pub(crate) version: ContentVersion,
}

/// One file an operation changed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FileEvidence {
    pub(crate) path: PathBuf,
    /// Its content digest before — the object id of the kept content when
    /// one was kept.
    pub(crate) before: ContentVersion,
    pub(crate) after: ContentVersion,
    /// The object id of the kept unified diff (`before` → `after`);
    /// `None` when either side was not kept in full.
    pub(crate) diff: Option<String>,
}

/// What an evidence record is missing. Any gap keeps a test from passing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum EvidenceGap {
    /// No trustworthy before side existed (a path nobody had read when a
    /// command ran, a content too large to keep).
    NoBeforeSide { path: PathBuf },
    /// The after side could not be kept in full.
    NoAfterSide { path: PathBuf },
    /// The command's output was cut at the capture limit.
    TruncatedOutput,
    /// The change cannot be attributed to a conversation and a run.
    Unattributed,
    /// Another conversation wrote the same path inside this window: the
    /// two contributions cannot be told apart from the diff alone.
    MixedWrites { paths: Vec<PathBuf> },
}

/// A command the executor ran — a test, a build — and what it returned.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CommandEvidence {
    pub(crate) command: String,
    pub(crate) exit_code: Option<i64>,
    /// The object id of the captured output.
    pub(crate) output: Option<String>,
    /// The versions of every path a conversation had read or wrote under
    /// the window when the command ran — what tells whether a test went
    /// stale.
    pub(crate) file_versions: Vec<FileDigest>,
}

/// One operation's evidence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OpEvidence {
    /// `{run}:{call}` — one call records once.
    pub(crate) id: String,
    pub(crate) source: EvidenceSource,
    pub(crate) call_id: String,
    pub(crate) tool: String,
    pub(crate) at: i64,
    pub(crate) files: Vec<FileEvidence>,
    pub(crate) command: Option<CommandEvidence>,
    pub(crate) gaps: Vec<EvidenceGap>,
}

/// What a recorded operation proves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Passed,
    Failed,
    Unverified,
}

impl OpEvidence {
    pub(crate) fn new(source: EvidenceSource, call_id: &str, tool: &str) -> Self {
        let run = source.run_id.clone().unwrap_or_default();
        let mut gaps = Vec::new();
        if !source.is_attributed() {
            gaps.push(EvidenceGap::Unattributed);
        }
        Self {
            id: format!("{run}:{call_id}"),
            source,
            call_id: call_id.to_owned(),
            tool: tool.to_owned(),
            at: chrono::Utc::now().timestamp_millis(),
            files: Vec::new(),
            command: None,
            gaps,
        }
    }

    // The verdict readers have no production caller until the review
    // slice (phase 4) judges a task's evidence; the unit tests pin them.
    #[allow(dead_code)]
    /// The verdict a test command earned from its record alone: `Passed`
    /// only on a clean exit with every requirement met; `Failed` on a
    /// non-zero exit; `Unverified` for everything a record cannot prove.
    /// A record without a command proves nothing by itself.
    pub(crate) fn verdict(&self) -> Verdict {
        let Some(command) = &self.command else {
            return Verdict::Unverified;
        };
        match command.exit_code {
            Some(0) if self.gaps.is_empty() && command.output.is_some() => Verdict::Passed,
            Some(0) | None => Verdict::Unverified,
            // A non-zero exit is a failure whatever else the record holds.
            Some(_) => Verdict::Failed,
        }
    }

    #[allow(dead_code)]
    /// The verdict against the disk right now: a test whose files moved
    /// since it ran describes a state that no longer exists.
    pub(crate) fn verdict_now(&self) -> Verdict {
        if self.verdict() == Verdict::Passed
            && let Some(command) = &self.command
            && command
                .file_versions
                .iter()
                .any(|digest| disk_version(&digest.path) != digest.version)
        {
            return Verdict::Unverified;
        }
        self.verdict()
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Document {
    #[serde(default)]
    ops: Vec<OpEvidence>,
}

/// One root chat's evidence: the object store and the per-owner documents.
pub(crate) struct EvidenceStore {
    dir: PathBuf,
    /// Serializes each document's read-modify-write.
    commits: Mutex<HashMap<String, ()>>,
}

impl EvidenceStore {
    /// The root chat's evidence directory under its collection.
    pub(crate) fn open(data_dir: &Path, root_chat_id: &str) -> Result<Self, String> {
        let dir = crate::orchestration::store::collection_dir(data_dir, root_chat_id)
            .ok_or_else(|| format!("root chat id {root_chat_id} is not path-safe"))?
            .join("evidence");
        std::fs::create_dir_all(dir.join("objects")).map_err(|error| error.to_string())?;
        Ok(Self {
            dir,
            commits: Mutex::new(HashMap::new()),
        })
    }

    fn document_path(&self, owner: &str) -> PathBuf {
        // An owner id that would escape the directory is hashed into a
        // safe name rather than sanitized into a colliding one.
        let name = if crate::store::id_is_path_safe(owner) {
            owner.to_owned()
        } else {
            format!("owner-{}", short_hash(owner.as_bytes()))
        };
        self.dir.join(format!("{name}.json"))
    }

    /// Keep `content` and return its object id (its content hash). Large
    /// objects land before anything references them.
    pub(crate) fn put(&self, content: &[u8]) -> Result<String, String> {
        let id = content_hash(content);
        let path = self.dir.join("objects").join(&id);
        if path.exists() {
            return Ok(id);
        }
        crate::store::write_atomic(&path, content).map_err(|error| error.to_string())?;
        Ok(id)
    }

    /// An object's content, when it was kept.
    #[allow(dead_code)]
    pub(crate) fn get(&self, id: &str) -> Result<Vec<u8>, String> {
        std::fs::read(self.dir.join("objects").join(id)).map_err(|error| error.to_string())
    }

    /// Append one operation's evidence to its owner's document — the
    /// objects are already in the store; this commits only the reference.
    /// A failed commit leaves the document as it was.
    pub(crate) fn record(&self, evidence: &OpEvidence) -> Result<(), String> {
        let owner = evidence.source.owner();
        let _commit = self
            .commits
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entry(owner.clone())
            .or_default();
        let path = self.document_path(&owner);
        let mut document: Document = match std::fs::read(&path) {
            Ok(bytes) if bytes.is_empty() => Document::default(),
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(document) => document,
                // A document that no longer parses is kept beside the new
                // one rather than blocking every later record — the bytes
                // stay for recovery, and the evidence moves on.
                Err(error) => {
                    let aside = path.with_extension(format!(
                        "corrupt-{}",
                        chrono::Utc::now().timestamp_millis()
                    ));
                    tracing::warn!(
                        target: "holt::orchestration",
                        %error,
                        aside = %aside.display(),
                        "an evidence document could not be read; starting a fresh one beside it"
                    );
                    let _ = std::fs::rename(&path, &aside);
                    Document::default()
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Document::default(),
            Err(error) => return Err(error.to_string()),
        };
        if document.ops.iter().any(|op| op.id == evidence.id) {
            return Ok(());
        }
        document.ops.push(evidence.clone());
        if document.ops.len() > OPS_LIMIT {
            document.ops.drain(..document.ops.len() - OPS_LIMIT);
        }
        let bytes = serde_json::to_vec_pretty(&document).map_err(|error| error.to_string())?;
        crate::store::write_atomic(&path, &bytes).map_err(|error| error.to_string())
    }

    /// One owner's recorded operations, oldest first.
    #[allow(dead_code)]
    pub(crate) fn ops(&self, owner: &str) -> Vec<OpEvidence> {
        let path = self.document_path(owner);
        std::fs::read(&path)
            .ok()
            .filter(|bytes| !bytes.is_empty())
            .and_then(|bytes| serde_json::from_slice::<Document>(&bytes).ok())
            .map(|document| document.ops)
            .unwrap_or_default()
    }

    #[allow(dead_code)]
    /// Re-verify one file's evidence: both kept contents hash to their
    /// digests and regenerate the kept diff. `Err` names what failed.
    pub(crate) fn verify(&self, file: &FileEvidence) -> Result<(), String> {
        let shown = file.path.display().to_string();
        let (before, after_id) = match (&file.before, &file.after) {
            (ContentVersion::Absent, ContentVersion::Present { hash, .. }) => {
                (Vec::new(), hash.clone())
            }
            (
                ContentVersion::Present {
                    hash: before_id, ..
                },
                ContentVersion::Present { hash: after_id, .. },
            ) => (self.get(before_id)?, after_id.clone()),
            _ => return Err(format!("{shown} kept no verifiable sides")),
        };
        if let ContentVersion::Present { hash, .. } = &file.before
            && content_hash(&before) != *hash
        {
            return Err(format!(
                "{shown}: the before content does not match its digest"
            ));
        }
        let after = self.get(&after_id)?;
        if content_hash(&after) != after_id {
            return Err(format!(
                "{shown}: the after content does not match its digest"
            ));
        }
        let diff_id = file
            .diff
            .as_deref()
            .ok_or_else(|| format!("{shown} kept no diff"))?;
        let kept = self.get(diff_id)?;
        if kept != diff_bytes(&file.path, &before, &after) {
            return Err(format!(
                "{shown}: the kept diff is not the diff of the kept sides"
            ));
        }
        Ok(())
    }
}

/// Every recorded operation that changed one of `paths`, across every
/// root chat's store — what an undo reads to learn who else wrote a path
/// before a restart (task 20). A document that cannot be read evidences
/// nothing and is skipped; a damaged one was already set aside by
/// [`EvidenceStore::record`].
pub(crate) fn ops_on(
    data_dir: &Path,
    paths: &std::collections::HashSet<PathBuf>,
) -> Vec<OpEvidence> {
    let Ok(roots) = std::fs::read_dir(data_dir.join("orchestration")) else {
        return Vec::new();
    };
    let mut ops = Vec::new();
    for root in roots.flatten() {
        let Ok(documents) = std::fs::read_dir(root.path().join("evidence")) else {
            continue;
        };
        for document in documents.flatten() {
            let path = document.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Some(document) = std::fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Document>(&bytes).ok())
            else {
                continue;
            };
            ops.extend(
                document
                    .ops
                    .into_iter()
                    .filter(|op| op.files.iter().any(|file| paths.contains(&file.path))),
            );
        }
    }
    ops
}

fn content_hash(content: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(content);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn short_hash(bytes: &[u8]) -> String {
    let full = content_hash(bytes);
    full[..16].to_owned()
}

/// The unified diff kept for a path: `before` → `after`, text only.
fn diff_bytes(path: &Path, before: &[u8], after: &[u8]) -> Vec<u8> {
    let (Ok(before), Ok(after)) = (
        String::from_utf8(before.to_vec()),
        String::from_utf8(after.to_vec()),
    ) else {
        return Vec::new();
    };
    holt_core::agent::harness::tools::edit_diff::generate_unified_patch(
        &path.display().to_string(),
        &before,
        &after,
        3,
    )
    .into_bytes()
}

fn no_before(path: PathBuf) -> EvidenceGap {
    EvidenceGap::NoBeforeSide { path }
}

fn no_after(path: PathBuf) -> EvidenceGap {
    EvidenceGap::NoAfterSide { path }
}

/// Keep one side of a change; `None` (with a gap pushed) when the side
/// cannot be kept in full.
fn keep_side(
    store: &EvidenceStore,
    gaps: &mut Vec<EvidenceGap>,
    path: &Path,
    version: &ContentVersion,
    bytes: Option<&Vec<u8>>,
    missing: fn(PathBuf) -> EvidenceGap,
) -> Option<Vec<u8>> {
    match (version, bytes) {
        // Nothing was there: there is nothing to keep.
        (ContentVersion::Absent, _) => Some(Vec::new()),
        (ContentVersion::Present { .. }, Some(bytes)) => match store.put(bytes) {
            Ok(_) => Some(bytes.clone()),
            Err(_) => {
                gaps.push(missing(path.to_path_buf()));
                None
            }
        },
        _ => {
            gaps.push(missing(path.to_path_buf()));
            None
        }
    }
}

/// Build one file's evidence from the captured sides: the sides and the
/// diff are stored first, then referenced. A side not kept in full becomes
/// a gap on `evidence`, never a silent omission — and with it no diff.
pub(crate) fn keep_file(
    store: &EvidenceStore,
    evidence: &mut OpEvidence,
    path: &Path,
    before: (ContentVersion, Option<Vec<u8>>),
    after: (ContentVersion, Option<Vec<u8>>),
) {
    let before_kept = keep_side(
        store,
        &mut evidence.gaps,
        path,
        &before.0,
        before.1.as_ref(),
        no_before,
    );
    let after_kept = keep_side(
        store,
        &mut evidence.gaps,
        path,
        &after.0,
        after.1.as_ref(),
        no_after,
    );
    let diff = match (&before_kept, &after_kept) {
        (Some(before_bytes), Some(after_bytes)) => {
            let patch = diff_bytes(path, before_bytes, after_bytes);
            (!patch.is_empty())
                .then(|| store.put(&patch).ok())
                .flatten()
        }
        _ => None,
    };
    evidence.files.push(FileEvidence {
        path: path.to_path_buf(),
        before: before.0,
        after: after.0,
        diff,
    });
}

/// What a call returned — a command's outcome as the tools observe it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CommandOutcome {
    pub(crate) command: String,
    pub(crate) exit_code: Option<i64>,
    pub(crate) output: String,
    pub(crate) truncated: bool,
}

impl fmt::Display for Verdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Verdict::Passed => "passed",
            Verdict::Failed => "failed",
            Verdict::Unverified => "unverified",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::orchestration::writes::{WriteCoordinator, WriteGuard, Writer};
    use std::sync::Arc;

    const ORIGINAL: &str = "alpha\nbeta\ngamma\n";
    const ROOT: &str = "chat-1";

    /// A scratch workspace (no Git anywhere) with its root chat's
    /// evidence store under a separate data directory.
    struct Scratch {
        _work: tempfile::TempDir,
        _data: tempfile::TempDir,
        root: PathBuf,
        data: PathBuf,
        store: Arc<EvidenceStore>,
        coordinator: Arc<WriteCoordinator>,
    }

    impl Scratch {
        fn new() -> Self {
            let work = tempfile::tempdir().unwrap();
            let data = tempfile::tempdir().unwrap();
            let root = work.path().canonicalize().unwrap();
            let data_dir = data.path().canonicalize().unwrap();
            let store = Arc::new(EvidenceStore::open(&data_dir, ROOT).unwrap());
            Self {
                _work: work,
                _data: data,
                root,
                data: data_dir,
                store,
                coordinator: Arc::new(WriteCoordinator::default()),
            }
        }

        fn path(&self, name: &str) -> PathBuf {
            self.root.join(name)
        }

        fn task(&self, name: &str, run: &str) -> Arc<WriteGuard> {
            WriteGuard::with_evidence(
                Arc::clone(&self.coordinator),
                Writer::Task {
                    root_chat_id: ROOT.into(),
                    task_id: name.into(),
                },
                run,
                &self.root,
                Arc::clone(&self.store),
            )
        }

        fn evidence_dir(&self) -> PathBuf {
            self.data.join("orchestration").join(ROOT).join("evidence")
        }
    }

    async fn read(guard: &WriteGuard, path: &Path) -> Result<String, String> {
        guard
            .read(path, async {
                std::fs::read_to_string(path).map_err(|error| error.to_string())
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

    fn present(version: &ContentVersion) -> &str {
        match version {
            ContentVersion::Present { hash, .. } => hash,
            other => panic!("expected a present version, got {other:?}"),
        }
    }

    /// A test command's record with the given exit status and output.
    fn test_record(source: EvidenceSource, call: &str, exit_code: Option<i64>) -> OpEvidence {
        let mut evidence = OpEvidence::new(source, call, "command");
        evidence.command = Some(CommandEvidence {
            command: "cargo test".into(),
            exit_code,
            output: Some("output-id".into()),
            file_versions: Vec::new(),
        });
        evidence
    }

    fn attributed(run: &str) -> EvidenceSource {
        EvidenceSource {
            root_chat_id: Some(ROOT.into()),
            task_id: Some("task-a".into()),
            run_id: Some(run.into()),
            child_doc_id: None,
        }
    }

    /// AC-05: two tasks change one file in turn; every change is on
    /// record under the task and the call that made it, with its own
    /// sides and a diff that re-verifies — never the run's whole diff
    /// credited to one side.
    #[tokio::test]
    async fn orchestration_evidence_two_tasks_editing_one_file_in_turn_are_each_verifiable_alone() {
        let scratch = Scratch::new();
        let file = scratch.path("settings.rs");
        std::fs::write(&file, ORIGINAL).unwrap();
        let first = scratch.task("task-a", "run-1");
        let second = scratch.task("task-b", "run-2");
        assert_eq!(read(&first, &file).await.unwrap(), ORIGINAL);
        assert_eq!(read(&second, &file).await.unwrap(), ORIGINAL);

        // Task A changes its segment; task B's edit from the old read is
        // refused — and a refused write evidences nothing.
        edit_on_disk(&first, &file, "alpha", "ALPHA", "a1")
            .await
            .unwrap();
        let refused = second
            .write(&file, "edit", "b0", async {
                std::fs::write(&file, "alpha\nBETA\ngamma\n").map_err(|error| error.to_string())
            })
            .await;
        assert!(refused.is_err());
        assert_eq!(read(&second, &file).await.unwrap(), "ALPHA\nbeta\ngamma\n");
        edit_on_disk(&second, &file, "beta", "BETA", "b1")
            .await
            .unwrap();
        assert_eq!(read(&first, &file).await.unwrap(), "ALPHA\nBETA\ngamma\n");
        edit_on_disk(&first, &file, "gamma", "GAMMA", "a2")
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "ALPHA\nBETA\nGAMMA\n"
        );

        // Each task's document holds exactly its own calls.
        let owner = |task: &str| format!("task-{task}");
        let first_ops = scratch.store.ops(&owner("task-a"));
        let second_ops = scratch.store.ops(&owner("task-b"));
        assert_eq!(
            first_ops
                .iter()
                .map(|op| op.call_id.as_str())
                .collect::<Vec<_>>(),
            vec!["a1", "a2"]
        );
        assert_eq!(
            second_ops
                .iter()
                .map(|op| op.call_id.as_str())
                .collect::<Vec<_>>(),
            vec!["b1"],
            "the refused b0 left no evidence"
        );
        for op in first_ops.iter().chain(&second_ops) {
            assert_eq!(
                op.source.task_id.as_deref(),
                Some(op.source.task_id.as_deref().unwrap())
            );
            assert!(op.source.is_attributed(), "{op:?}");
            assert_eq!(op.tool, "edit");
            assert!(op.gaps.is_empty(), "{op:?}");
            assert_eq!(op.files.len(), 1, "one call, one file: {op:?}");
            scratch
                .store
                .verify(&op.files[0])
                .expect("each change re-verifies");
        }
        assert_eq!(first_ops[0].source.task_id.as_deref(), Some("task-a"));
        assert_eq!(first_ops[0].source.run_id.as_deref(), Some("run-1"));
        assert_eq!(first_ops[0].id, "run-1:a1");

        // Each diff is that call's change alone.
        let diff = |op: &OpEvidence| {
            String::from_utf8(
                scratch
                    .store
                    .get(op.files[0].diff.as_ref().unwrap())
                    .unwrap(),
            )
            .unwrap()
        };
        assert!(
            diff(&first_ops[0]).contains("+ALPHA"),
            "{}",
            diff(&first_ops[0])
        );
        assert!(
            !diff(&first_ops[0]).contains("BETA"),
            "{}",
            diff(&first_ops[0])
        );
        assert!(
            diff(&second_ops[0]).contains("+BETA"),
            "{}",
            diff(&second_ops[0])
        );
        assert!(
            !diff(&second_ops[0]).contains("+ALPHA") && !diff(&second_ops[0]).contains("-ALPHA"),
            "task A's change is not credited to task B: {}",
            diff(&second_ops[0])
        );
        assert!(diff(&first_ops[1]).contains("+GAMMA"));
        assert!(!diff(&first_ops[1]).contains("+BETA"));

        // The chain is whole: each call's before is the previous call's
        // after, and the last after is the file on disk.
        assert_eq!(first_ops[0].files[0].after, second_ops[0].files[0].before);
        assert_eq!(second_ops[0].files[0].after, first_ops[1].files[0].before);
        assert_eq!(
            present(&first_ops[1].files[0].after),
            present(&disk_version(&file))
        );
    }

    /// AC-05 (No Project): a locatable write in a folder without Git keeps
    /// its sides and diff, the document carries references only, and a
    /// later change re-verifies the same way.
    #[tokio::test]
    async fn orchestration_evidence_a_locatable_write_without_git_keeps_sides_and_diff() {
        let scratch = Scratch::new();
        assert!(scratch.store.ops("task-task-a").is_empty());
        let file = scratch.path("src/notes.md");
        let task = scratch.task("task-a", "run-1");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        task.write(&file, "write", "w1", async {
            std::fs::write(&file, "hello from a plain folder\n").map_err(|error| error.to_string())
        })
        .await
        .unwrap();

        let ops = scratch.store.ops("task-task-a");
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0].files[0].before, ContentVersion::Absent);
        scratch.store.verify(&ops[0].files[0]).unwrap();
        let diff = scratch
            .store
            .get(ops[0].files[0].diff.as_ref().unwrap())
            .unwrap();
        assert!(
            String::from_utf8(diff.clone())
                .unwrap()
                .contains("+hello from a plain folder"),
            "{}",
            String::from_utf8_lossy(&diff)
        );
        let after = scratch.store.get(present(&ops[0].files[0].after)).unwrap();
        assert_eq!(after, b"hello from a plain folder\n");

        // The document lists references, never bodies.
        let document =
            std::fs::read_to_string(scratch.evidence_dir().join("task-task-a.json")).unwrap();
        assert!(
            !document.contains("hello from a plain folder"),
            "{document}"
        );
        assert!(document.contains("diff"), "{document}");
        // A new file has no before side to keep: its after content and
        // its diff are the objects.
        assert_eq!(
            std::fs::read_dir(scratch.evidence_dir().join("objects"))
                .unwrap()
                .count(),
            2
        );

        // A second change on top: its before is the first after.
        edit_on_disk(&task, &file, "hello", "HELLO", "w2")
            .await
            .unwrap();
        let ops = scratch.store.ops("task-task-a");
        assert_eq!(ops.len(), 2);
        assert_eq!(ops[0].files[0].after, ops[1].files[0].before);
        scratch.store.verify(&ops[1].files[0]).unwrap();
        // One document and the object directory — nothing else per change.
        let mut entries = std::fs::read_dir(scratch.evidence_dir())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        entries.sort();
        assert_eq!(entries, vec!["objects", "task-task-a.json"]);
    }

    /// AC-10/AC-11: nothing forges a pass — a failed command, a test gone
    /// stale, a source nobody can attribute, a truncated capture, a path
    /// with no trustworthy before side, a window over co-owned files, and
    /// an evidence write that failed all read as less than passed.
    #[tokio::test]
    async fn orchestration_evidence_a_failed_command_a_stale_test_an_unknown_source_and_a_failed_write_never_pass()
     {
        // A failed command.
        assert_eq!(
            test_record(attributed("run-1"), "c1", Some(2)).verdict(),
            Verdict::Failed
        );
        // A clean command with everything in order passes.
        assert_eq!(
            test_record(attributed("run-1"), "c2", Some(0)).verdict(),
            Verdict::Passed
        );
        // No exit status (a timeout, a spawn failure, a tool that is not a
        // shell command) proves nothing.
        assert_eq!(
            test_record(attributed("run-1"), "c3", None).verdict(),
            Verdict::Unverified
        );

        // A source that names no conversation and run.
        let mut unknown = test_record(
            EvidenceSource {
                root_chat_id: None,
                task_id: None,
                run_id: None,
                child_doc_id: None,
            },
            "c4",
            Some(0),
        );
        assert_eq!(unknown.verdict(), Verdict::Unverified);
        assert_eq!(unknown.gaps, vec![EvidenceGap::Unattributed]);
        unknown.gaps.clear();
        assert_eq!(
            unknown.verdict(),
            Verdict::Passed,
            "the gap was the only thing missing"
        );

        // A test that went stale: the file it ran against moved since.
        let scratch = Scratch::new();
        let file = scratch.path("under-test.rs");
        std::fs::write(&file, ORIGINAL).unwrap();
        let mut stale = test_record(attributed("run-1"), "c5", Some(0));
        stale.command.as_mut().unwrap().file_versions = vec![FileDigest {
            path: file.clone(),
            version: disk_version(&file),
        }];
        assert_eq!(stale.verdict(), Verdict::Passed);
        assert_eq!(stale.verdict_now(), Verdict::Passed);
        std::fs::write(&file, "changed after the test ran\n").unwrap();
        assert_eq!(
            stale.verdict(),
            Verdict::Passed,
            "the record itself still says what it saw"
        );
        assert_eq!(
            stale.verdict_now(),
            Verdict::Unverified,
            "but it no longer describes the files"
        );

        // A path with no trustworthy before side: the record says so, and
        // a test over it cannot pass.
        let mut gapped = OpEvidence::new(attributed("run-1"), "c6", "command");
        keep_file(
            &scratch.store,
            &mut gapped,
            &file,
            (ContentVersion::Unseen, None),
            (disk_version(&file), std::fs::read(&file).ok()),
        );
        assert_eq!(
            gapped.gaps,
            vec![EvidenceGap::NoBeforeSide { path: file.clone() }]
        );
        gapped.command = test_record(attributed("run-1"), "c6", Some(0)).command;
        assert_eq!(gapped.verdict(), Verdict::Unverified);

        // An evidence write that fails leaves no record at all: there is
        // nothing that could read as a pass.
        let blocked_owner = "task-blocked";
        std::fs::create_dir_all(scratch.evidence_dir().join(format!("{blocked_owner}.json")))
            .unwrap();
        let record = test_record(
            EvidenceSource {
                task_id: Some("blocked".into()),
                ..attributed("run-1")
            },
            "c7",
            Some(0),
        );
        assert_eq!(record.source.owner(), blocked_owner);
        assert!(
            scratch.store.record(&record).is_err(),
            "a document that cannot be committed refuses"
        );
        assert!(
            scratch.store.ops(blocked_owner).is_empty(),
            "no partial record survives a failed commit"
        );

        // A document that no longer parses is set aside, not lost — and
        // never read as evidence of anything.
        let stale_owner = "task-damaged";
        std::fs::write(
            scratch.evidence_dir().join(format!("{stale_owner}.json")),
            b"{\"ops\": [{\"id\": \"run-1:old\"",
        )
        .unwrap();
        assert!(
            scratch.store.ops(stale_owner).is_empty(),
            "an unreadable document evidences nothing"
        );
        let repaired = test_record(
            EvidenceSource {
                task_id: Some("damaged".into()),
                ..attributed("run-2")
            },
            "c8",
            Some(0),
        );
        scratch.store.record(&repaired).unwrap();
        assert_eq!(
            scratch
                .store
                .ops(stale_owner)
                .iter()
                .map(|op| op.call_id.as_str())
                .collect::<Vec<_>>(),
            vec!["c8"]
        );
        assert!(
            std::fs::read_dir(scratch.evidence_dir())
                .unwrap()
                .filter_map(|entry| entry.ok())
                .any(|entry| entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("task-damaged.corrupt-")),
            "the damaged bytes are kept beside the fresh document"
        );

        // The same through the guard: a store whose document cannot be
        // committed never blocks the work, records nothing it could not
        // write, and names the failure.
        let blocked_task = scratch.task("blocked", "run-3");
        let blocked_file = scratch.path("blocked.rs");
        blocked_task
            .write(&blocked_file, "write", "p0", async {
                std::fs::write(&blocked_file, "still done\n").map_err(|error| error.to_string())
            })
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&blocked_file).unwrap(),
            "still done\n"
        );
        assert!(scratch.store.ops("task-task-blocked").is_empty());
        assert_eq!(
            scratch.coordinator.evidence_failures().len(),
            1,
            "{:?}",
            scratch.coordinator.evidence_failures()
        );
        assert!(scratch.coordinator.evidence_failures()[0].contains("p0"));

        // A store that cannot be opened evidences nothing and never blocks
        // the work.
        let blocked = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(blocked.path().join("orchestration")).unwrap();
        std::fs::write(
            blocked.path().join("orchestration").join(ROOT),
            b"not a directory",
        )
        .unwrap();
        assert!(EvidenceStore::open(blocked.path(), ROOT).is_err());
        let unguarded = WriteGuard::with(
            Arc::clone(&scratch.coordinator),
            Writer::Task {
                root_chat_id: ROOT.into(),
                task_id: "task-plain".into(),
            },
            "run-9",
            &scratch.root,
            None,
        );
        let plain = scratch.path("plain.rs");
        unguarded
            .write(&plain, "write", "p1", async {
                std::fs::write(&plain, "written without a store\n")
                    .map_err(|error| error.to_string())
            })
            .await
            .unwrap();
        assert!(scratch.store.ops("task-task-plain").is_empty());
        assert_eq!(
            std::fs::read_to_string(&plain).unwrap(),
            "written without a store\n"
        );
    }

    /// AC-11: a command's evidence is captured as it ran — the command,
    /// the exit status, the output, and the file versions — and a window
    /// over a file another conversation also wrote is marked mixed, so
    /// its diff is never credited to one side.
    #[tokio::test]
    async fn orchestration_evidence_a_command_window_keeps_what_it_ran_against_and_marks_mixed_writes()
     {
        let scratch = Scratch::new();
        let file = scratch.path("shared.rs");
        std::fs::write(&file, ORIGINAL).unwrap();
        let task = scratch.task("task-a", "run-1");
        let other = scratch.task("task-b", "run-2");
        read(&task, &file).await.unwrap();
        read(&other, &file).await.unwrap();
        edit_on_disk(&other, &file, "beta", "BETA", "b1")
            .await
            .unwrap();
        read(&task, &file).await.unwrap();

        // The task's test command runs against the file as it stands.
        let window = task.open_command_window(&scratch.root).await;
        let passed = CommandOutcome {
            command: "bash cargo test".into(),
            exit_code: Some(0),
            output: "test result: ok. 3 passed\n".into(),
            truncated: false,
        };
        window.record("c1", &passed);

        let ops = scratch.store.ops("task-task-a");
        assert_eq!(
            ops.len(),
            1,
            "the command changed no file: its record is the test itself"
        );
        let command = ops[0].command.as_ref().unwrap();
        assert_eq!(command.command, "bash cargo test");
        assert_eq!(command.exit_code, Some(0));
        assert_eq!(
            String::from_utf8(scratch.store.get(command.output.as_ref().unwrap()).unwrap())
                .unwrap(),
            "test result: ok. 3 passed\n"
        );
        assert_eq!(
            command.file_versions.len(),
            1,
            "the path the conversations had read"
        );
        assert_eq!(command.file_versions[0].path, file);
        assert_eq!(command.file_versions[0].version, disk_version(&file));
        assert!(ops[0].files.is_empty(), "no file moved: no file evidence");
        assert_eq!(ops[0].verdict(), Verdict::Passed);
        assert_eq!(ops[0].verdict_now(), Verdict::Passed);
        std::fs::write(&file, "changed after the test ran\n").unwrap();
        assert_eq!(
            ops[0].verdict_now(),
            Verdict::Unverified,
            "the test no longer describes the file"
        );

        // A window that changes a file another conversation also wrote is
        // mixed, and a failed command stays failed with its change kept.
        let window = task.open_command_window(&scratch.root).await;
        std::fs::write(&file, "ALPHA\nBETA\ngamma\n").unwrap();
        window.record(
            "c2",
            &CommandOutcome {
                command: "bash cargo build".into(),
                exit_code: Some(101),
                output: "error: could not compile".into(),
                truncated: false,
            },
        );
        let ops = scratch.store.ops("task-task-a");
        assert_eq!(ops.len(), 2);
        assert_eq!(ops[1].verdict(), Verdict::Failed);
        assert_eq!(
            ops[1].files.len(),
            1,
            "the failed command's partial write is kept"
        );
        scratch.store.verify(&ops[1].files[0]).unwrap();
        assert_eq!(
            ops[1].gaps,
            vec![EvidenceGap::MixedWrites {
                paths: vec![file.clone()],
            }],
            "{:?}",
            ops[1].gaps
        );
        // Had it exited cleanly, the mixed file still keeps it from a pass.
        let mut clean = ops[1].clone();
        clean.command.as_mut().unwrap().exit_code = Some(0);
        assert_eq!(clean.verdict(), Verdict::Unverified);

        // A truncated capture is stated, not passed off as whole.
        let window = task.open_command_window(&scratch.root).await;
        let mut huge = String::new();
        while huge.len() < 70 * 1024 {
            huge.push_str("0123456789abcdef");
        }
        window.record(
            "c3",
            &CommandOutcome {
                command: "bash cargo test -- --nocapture".into(),
                exit_code: Some(0),
                output: huge,
                truncated: false,
            },
        );
        let ops = scratch.store.ops("task-task-a");
        assert_eq!(ops[2].gaps, vec![EvidenceGap::TruncatedOutput]);
        assert_eq!(ops[2].verdict(), Verdict::Unverified);
        assert_eq!(
            ops[2]
                .command
                .as_ref()
                .unwrap()
                .output
                .as_ref()
                .map(|id| scratch.store.get(id).unwrap().len()),
            Some(64 * 1024)
        );
    }
}
