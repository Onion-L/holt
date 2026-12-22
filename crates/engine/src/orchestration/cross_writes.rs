//! Who else wrote a path an undo — a Turn restore or a rewind — is about
//! to write back (dynamic-orchestration task 20, §3.6 pt 5 — REQ-02/05/06;
//! AC-05, AC-12). Both put older bytes back, and the content checks they
//! already ran only see the disk: a file that holds exactly what the Turn
//! or the last step left is writable, whoever wrote those bytes in
//! between. The write records answer that — the coordinator's log for
//! this process ([`super::writes`]), the evidence documents on disk for
//! everything before a restart ([`super::evidence`]).
//!
//! The rule is an interval. An undo's own writes on a path bracket
//! everything it would erase: a restore goes back to the Turn's start, so
//! any other writer's change between that start and the settle is inside
//! what the record shows; a rewind goes back to its first step's before
//! side, so a change between the first and the last rewound step on that
//! path is folded into a later step. A change before the interval is
//! preserved (it is in the bytes going back), and one after it moves the
//! disk, which the content check already refuses — the records only add
//! the name.
//!
//! Out of reach, by construction: a change made outside the process
//! leaves no record. The content check still refuses it; nothing names
//! who made it.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use holt_proto::UndoWriter;

use super::evidence::EvidenceSource;
use super::writes::{WriteCoordinator, Writer};

/// The conversation an undo belongs to: whose writes are its own work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Undoer {
    /// A main chat's Turns — the writes of its subagents are its own.
    Chat { chat_id: String },
    /// A task's runs under a root chat — the writes of the subagents it
    /// spawned are its own.
    Task {
        root_chat_id: String,
        task_id: String,
    },
}

impl Undoer {
    /// Whether `writer`'s writes are the undoer's own work.
    pub(crate) fn owns(&self, writer: &Writer) -> bool {
        match self {
            Self::Chat { chat_id } => match writer {
                Writer::Main { chat_id: id } | Writer::Subagent { chat_id: id, .. } => {
                    id == chat_id
                }
                _ => false,
            },
            Self::Task {
                root_chat_id,
                task_id,
            } => match writer {
                Writer::Task {
                    root_chat_id: root,
                    task_id: id,
                } => root == root_chat_id && id == task_id,
                Writer::Subagent { chat_id, .. } => chat_id == task_id,
                _ => false,
            },
        }
    }

    /// The writer an undo's own writes are recorded under.
    pub(crate) fn writer(&self) -> Writer {
        match self {
            Self::Chat { chat_id } => Writer::Main {
                chat_id: chat_id.clone(),
            },
            Self::Task {
                root_chat_id,
                task_id,
            } => Writer::Task {
                root_chat_id: root_chat_id.clone(),
                task_id: task_id.clone(),
            },
        }
    }
}

/// The writer an evidence source recorded its change under.
fn writer_of(source: &EvidenceSource) -> Writer {
    if let Some(task_id) = &source.task_id {
        return Writer::Task {
            root_chat_id: source
                .root_chat_id
                .clone()
                .unwrap_or_else(|| task_id.clone()),
            task_id: task_id.clone(),
        };
    }
    match (&source.root_chat_id, &source.child_doc_id) {
        (Some(chat_id), Some(doc_id)) => Writer::Subagent {
            chat_id: chat_id.clone(),
            doc_id: doc_id.clone(),
        },
        (Some(chat_id), None) => Writer::Main {
            chat_id: chat_id.clone(),
        },
        _ => Writer::Editor,
    }
}

/// One change that landed on a path: who made it, and when (epoch
/// millis).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Landed {
    writer: Writer,
    started_at: i64,
    at: i64,
}

// Editor saves belong to a workspace, not to any one chat. Only the
// timestamps are needed to test undo intervals. Do not retain file contents
// or plaintext paths. Editor writes to the same path share the path lock.
fn editor_log(data_dir: &Path, path: &Path) -> PathBuf {
    data_dir
        .join("editor-writes")
        .join(super::writes::hash(path.as_os_str().as_encoded_bytes()))
}

pub(super) fn record_editor_change(
    data_dir: &Path,
    path: &Path,
    started_at: i64,
    at: i64,
) -> std::io::Result<()> {
    use std::io::Write;
    let log = editor_log(data_dir, path);
    std::fs::create_dir_all(log.parent().expect("editor log directory"))?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)?;
    file.write_all(format!("{started_at} {at}\n").as_bytes())?;
    file.sync_data()
}

/// Every recorded change on the paths an undo touches — the undoer's own
/// and everyone else's, oldest first per path.
#[derive(Default)]
pub(crate) struct CrossIndex {
    writes: HashMap<PathBuf, Vec<Landed>>,
}

impl CrossIndex {
    /// The index over `paths` (canonical, as the write guard lands them):
    /// the engine's write log, then every root chat's evidence.
    pub(crate) fn open(data_dir: &Path, paths: &HashSet<PathBuf>) -> Self {
        Self::over(super::writes::coordinator(), data_dir, paths)
    }

    /// The same index over one coordinator — the engine's, or a test's.
    pub(crate) fn over(
        coordinator: std::sync::Arc<WriteCoordinator>,
        data_dir: &Path,
        paths: &HashSet<PathBuf>,
    ) -> Self {
        let mut index = Self::default();
        for path in paths {
            if let Ok(times) = std::fs::read_to_string(editor_log(data_dir, path)) {
                for line in times.lines() {
                    if let Some((start, end)) = line.split_once(' ')
                        && let (Ok(start), Ok(end)) = (start.parse(), end.parse())
                    {
                        index.push(path, Writer::Editor, start, end);
                    }
                }
            }
            for record in coordinator.records_of(path) {
                // A write that left the bytes as they were erased nothing.
                if record.before != record.after {
                    index.push(path, record.writer.clone(), record.started_at, record.at);
                }
            }
        }
        for op in super::evidence::ops_on(data_dir, paths) {
            let writer = writer_of(&op.source);
            for file in &op.files {
                if file.before != file.after && paths.contains(&file.path) {
                    index.push(&file.path, writer.clone(), op.at, op.at);
                }
            }
        }
        for writes in index.writes.values_mut() {
            writes.sort_by_key(|landed| landed.at);
        }
        index
    }

    fn push(&mut self, path: &Path, writer: Writer, started_at: i64, at: i64) {
        self.writes
            .entry(path.to_path_buf())
            .or_default()
            .push(Landed {
                writer,
                started_at,
                at,
            });
    }

    fn on(&self, path: &Path) -> &[Landed] {
        self.writes.get(path).map(Vec::as_slice).unwrap_or(&[])
    }

    /// The first change on `path` inside `[lo, hi]` by anyone but
    /// `undoer` — the one the undo would erase without the disk ever
    /// showing it.
    pub(crate) fn crossed_between(
        &self,
        undoer: &Undoer,
        path: &Path,
        lo: i64,
        hi: i64,
    ) -> Option<&Writer> {
        self.on(path)
            .iter()
            .filter(|landed| landed.at >= lo && landed.started_at <= hi)
            .map(|landed| &landed.writer)
            .find(|writer| !undoer.owns(writer))
    }

    /// The latest change on `path` by anyone but `undoer` — who moved a
    /// file the content check refuses, when a record names the writer.
    pub(crate) fn last_cross(&self, undoer: &Undoer, path: &Path) -> Option<&Writer> {
        self.on(path)
            .iter()
            .rev()
            .map(|landed| &landed.writer)
            .find(|writer| !undoer.owns(writer))
    }
}

/// How an undo's reply names a writer: the engine's ids, with the titles
/// the chat list and the task list show — read once per request, so the
/// reply never blocks on a registry.
#[derive(Default)]
pub(crate) struct Names {
    chats: HashMap<String, Option<String>>,
    tasks: HashMap<String, Option<String>>,
}

impl Names {
    pub(crate) fn of(runtime: &crate::agent::AgentRuntime) -> Self {
        let chats = {
            let chats = runtime
                .chats
                .read()
                .unwrap_or_else(|error| error.into_inner());
            chats
                .iter()
                .map(|chat| (chat.id.clone(), chat.title.clone()))
                .collect::<HashMap<_, _>>()
        };
        // Task titles come from the collections this process already
        // opened; opening one just to name a writer is not worth a read.
        let mut tasks = HashMap::new();
        for chat_id in chats.keys() {
            if let Some(collection) = runtime.cached_task_collection(chat_id) {
                for task in collection.snapshot().tasks {
                    tasks.insert(task.task_id, Some(task.title));
                }
            }
        }
        Self { chats, tasks }
    }

    /// The reply's name for a writer.
    pub(crate) fn call(&self, writer: &Writer) -> UndoWriter {
        let title = |chat_id: &str| self.chats.get(chat_id).cloned().flatten();
        match writer {
            Writer::Task { task_id, .. } => UndoWriter::Task {
                task_id: task_id.clone(),
                title: self.tasks.get(task_id).cloned().flatten(),
            },
            Writer::Main { chat_id } => UndoWriter::Chat {
                chat_id: chat_id.clone(),
                title: title(chat_id),
            },
            Writer::Subagent { chat_id, doc_id } => UndoWriter::Subagent {
                chat_id: chat_id.clone(),
                title: title(chat_id),
                doc_id: doc_id.clone(),
            },
            Writer::Editor => UndoWriter::Editor,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::orchestration::evidence::{EvidenceSource, EvidenceStore, OpEvidence, keep_file};
    use crate::orchestration::writes::{ContentVersion, WriteGuard};

    struct Scratch {
        _dir: tempfile::TempDir,
        data: PathBuf,
        root: PathBuf,
    }

    impl Scratch {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("a scratch directory");
            let root = dir.path().canonicalize().expect("the canonical path");
            Self {
                _dir: dir,
                data: root.join("data"),
                root,
            }
        }

        fn path(&self, name: &str) -> PathBuf {
            self.root.join(name)
        }
    }

    /// A chat's guard on `coordinator`, its changes evidenced in its own
    /// root's store.
    fn chat(coordinator: &Arc<WriteCoordinator>, scratch: &Scratch, id: &str) -> Arc<WriteGuard> {
        let evidence = Arc::new(EvidenceStore::open(&scratch.data, id).expect("a store"));
        WriteGuard::with_evidence(
            Arc::clone(coordinator),
            Writer::Main { chat_id: id.into() },
            "run-1",
            &scratch.root,
            evidence,
        )
    }

    /// Read then write, the way a conversation in a shared workspace must.
    async fn put(guard: &WriteGuard, path: &Path, text: &str) {
        guard
            .read(path, async { Ok::<(), String>(()) })
            .await
            .expect("the read registers");
        guard
            .write(path, "write", "w", async {
                std::fs::write(path, text).map_err(|error| error.to_string())
            })
            .await
            .expect("the write lands");
    }

    #[tokio::test]
    async fn orchestration_cross_writes_snapshot_during_editor_save_is_protected_after_restart() {
        let scratch = Scratch::new();
        let path = scratch.path("shared.txt");
        let coordinator = Arc::new(WriteCoordinator::default());
        let snapshot = coordinator
            .editor_write(
                &scratch.data,
                &scratch.root,
                std::slice::from_ref(&path),
                "save",
                async {
                    std::fs::write(&path, "user edit").unwrap();
                    let snapshot = chrono::Utc::now().timestamp_millis();
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    snapshot
                },
            )
            .await;
        let undoer = Undoer::Chat {
            chat_id: "chat".into(),
        };
        let paths = HashSet::from([path.clone()]);
        for source in [coordinator, Arc::new(WriteCoordinator::default())] {
            let index = CrossIndex::over(source, &scratch.data, &paths);
            assert_eq!(
                index.crossed_between(&undoer, &path, snapshot, snapshot),
                Some(&Writer::Editor)
            );
        }
    }

    #[tokio::test]
    async fn orchestration_cross_writes_a_change_inside_the_undo_window_is_crossed_and_one_outside_is_not()
     {
        let scratch = Scratch::new();
        let coordinator = Arc::new(WriteCoordinator::default());
        let mine = chat(&coordinator, &scratch, "chat-mine");
        let theirs = chat(&coordinator, &scratch, "chat-theirs");
        let path = scratch.path("shared.txt");
        let theirs_writer = Writer::Main {
            chat_id: "chat-theirs".into(),
        };
        let mine_writer = Writer::Main {
            chat_id: "chat-mine".into(),
        };
        put(&mine, &path, "mine\n").await;
        put(&theirs, &path, "theirs\n").await;
        let paths = HashSet::from([path.clone()]);
        let index = CrossIndex::over(Arc::clone(&coordinator), &scratch.data, &paths);
        let undoer = Undoer::Chat {
            chat_id: "chat-mine".into(),
        };
        let at = |writer: &Writer| {
            index
                .on(&path)
                .iter()
                .find(|landed| &landed.writer == writer)
                .map(|landed| landed.at)
                .expect("the write is on record")
        };
        let (mine_at, theirs_at) = (at(&mine_writer), at(&theirs_writer));

        // The other chat's write is inside the window, and only there.
        assert_eq!(
            index.crossed_between(&undoer, &path, mine_at, theirs_at + 1),
            Some(&theirs_writer)
        );
        assert_eq!(
            index.crossed_between(&undoer, &path, mine_at, mine_at),
            None
        );
        // Who moved the file last, for a refusal the content check makes.
        assert_eq!(index.last_cross(&undoer, &path), Some(&theirs_writer));
        assert_eq!(
            index.last_cross(
                &Undoer::Chat {
                    chat_id: "chat-theirs".into(),
                },
                &path
            ),
            Some(&mine_writer)
        );
    }

    #[test]
    fn orchestration_cross_writes_the_index_reads_a_restart_from_the_evidence_documents() {
        let scratch = Scratch::new();
        let path = scratch.path("kept.txt");
        std::fs::write(&path, "after\n").expect("the file");
        // A record written by a process that is gone: evidence on disk, no
        // write log (the coordinator here is empty).
        let store = EvidenceStore::open(&scratch.data, "chat-gone").expect("a store");
        let mut evidence = OpEvidence::new(
            EvidenceSource {
                root_chat_id: None,
                task_id: Some("task-7".into()),
                run_id: Some("run-9".into()),
                child_doc_id: None,
            },
            "call-1",
            "write",
        );
        keep_file(
            &store,
            &mut evidence,
            &path,
            (ContentVersion::Absent, None),
            (
                ContentVersion::Present {
                    hash: "h".into(),
                    len: 6,
                },
                Some(b"after\n".to_vec()),
            ),
        );
        store.record(&evidence).expect("the record commits");

        let index = CrossIndex::over(
            Arc::new(WriteCoordinator::default()),
            &scratch.data,
            &HashSet::from([path.clone()]),
        );
        let task = Writer::Task {
            root_chat_id: "task-7".into(),
            task_id: "task-7".into(),
        };
        assert_eq!(
            index.crossed_between(
                &Undoer::Chat {
                    chat_id: "chat-now".into(),
                },
                &path,
                0,
                i64::MAX
            ),
            Some(&task)
        );
        // The task's own undo does not count its own earlier write.
        assert_eq!(
            index.crossed_between(
                &Undoer::Task {
                    root_chat_id: "task-7".into(),
                    task_id: "task-7".into(),
                },
                &path,
                0,
                i64::MAX
            ),
            None
        );
    }

    #[test]
    fn orchestration_cross_writes_the_undoer_owns_its_subagents_but_not_its_tasks() {
        let chat = Undoer::Chat {
            chat_id: "root".into(),
        };
        assert!(chat.owns(&Writer::Main {
            chat_id: "root".into()
        }));
        assert!(chat.owns(&Writer::Subagent {
            chat_id: "root".into(),
            doc_id: "child-doc".into(),
        }));
        // A task under the same root is another executor: its writes are
        // not the main chat's Turn.
        assert!(!chat.owns(&Writer::Task {
            root_chat_id: "root".into(),
            task_id: "task-1".into(),
        }));
        assert!(!chat.owns(&Writer::Editor));

        let task = Undoer::Task {
            root_chat_id: "root".into(),
            task_id: "task-1".into(),
        };
        assert!(task.owns(&Writer::Task {
            root_chat_id: "root".into(),
            task_id: "task-1".into(),
        }));
        // A subagent the task's run spawned carries the task as its
        // parent chat.
        assert!(task.owns(&Writer::Subagent {
            chat_id: "task-1".into(),
            doc_id: "child-doc".into(),
        }));
        assert!(!task.owns(&Writer::Main {
            chat_id: "root".into()
        }));

        assert_eq!(
            chat.writer(),
            Writer::Main {
                chat_id: "root".into()
            }
        );
        assert_eq!(
            task.writer(),
            Writer::Task {
                root_chat_id: "root".into(),
                task_id: "task-1".into(),
            }
        );
    }
}
