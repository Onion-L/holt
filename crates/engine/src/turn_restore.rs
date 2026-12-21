//! Turn restore: write a settled Turn's pre-Turn content back from its
//! persisted record (`turn_change_store`). Plain file I/O, no Git — the
//! record is a content snapshot, so a restore is "put `old_text` back",
//! gated per file on the disk still hashing to the record's
//! `new_content_hash`. A file that moved on since settlement is refused,
//! never merged.
//!
//! The disk check cannot see one cross change (dynamic-orchestration task
//! 20): the record's new side is the settle-time file, so a write another
//! executor — a task, another chat, the editor — landed between the Turn's
//! start and its settle is inside what the record shows as the Turn's own.
//! The write records answer it: such a write is refused as mixed, naming
//! who made it; and when the disk did move, the refusal names who wrote it
//! last, when a record does.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use holt_proto::{
    TurnFileChange, TurnFileChangeStatus, TurnRestoreFile, TurnRestoreOutcome, TurnRestoreOverlap,
    TurnRestoreRefusal, TurnRestoreReply, UndoWriter,
};

use crate::git::{TurnFileContent, sha256_hex};
use crate::orchestration::cross_writes::{CrossIndex, Names, Undoer};
use crate::turn_change_store::TurnChangeRecord;

/// What a restore needs to know about the other writers of its paths.
#[derive(Default)]
pub(crate) struct Undo {
    pub(crate) undoer: Option<Undoer>,
    pub(crate) index: CrossIndex,
    pub(crate) names: Names,
    /// When the undone Turn started (epoch millis): the record's before
    /// side is the file as it stood then, so every other writer's change
    /// from then to the settle is inside the after side.
    pub(crate) started_at: Option<i64>,
}

impl Undo {
    /// The writer whose change the undo would erase without the disk
    /// showing it: a change of anyone but the undoer inside `[lo, hi]` on
    /// a path it covers.
    pub(crate) fn mixed_between(
        &self,
        path: Option<&Path>,
        lo: i64,
        hi: i64,
    ) -> Option<UndoWriter> {
        let (undoer, path) = self.ready(path)?;
        self.index
            .crossed_between(undoer, path, lo, hi)
            .map(|writer| self.names.call(writer))
    }

    /// A restore's window: the whole Turn, from the message that started
    /// it to the settle.
    fn mixed(&self, path: Option<&Path>, settled_at: i64) -> Option<UndoWriter> {
        self.mixed_between(path, self.started_at?, settled_at)
    }

    /// Who wrote a file last when the disk no longer holds what the undo
    /// expects, when a record names the writer.
    pub(crate) fn last_writer(&self, path: Option<&Path>) -> Option<UndoWriter> {
        let (undoer, path) = self.ready(path)?;
        self.index
            .last_cross(undoer, path)
            .map(|writer| self.names.call(writer))
    }

    fn ready<'a>(&'a self, path: Option<&'a Path>) -> Option<(&'a Undoer, &'a Path)> {
        Some((self.undoer.as_ref()?, path?))
    }
}

/// The canonical paths the work-tree-relative `relatives` land on under
/// `workdir`, sorted and deduplicated — the paths an undo locks and
/// records. A relative that resolves to nothing (outside the tree) is not
/// an undo's to touch.
pub(crate) fn undo_landings(workdir: &Path, relatives: &[String]) -> Vec<PathBuf> {
    let mut paths = relatives
        .iter()
        .filter_map(|relative| landing_of(workdir, relative))
        .collect::<Vec<_>>();
    paths.sort();
    paths.dedup();
    paths
}

/// The undo context over `landings` ([`undo_landings`]): every recorded
/// change on them, the undoer's own writer, how the reply names writers,
/// and when the undone Turn started. Reads every root chat's evidence, so
/// it belongs on a blocking thread.
pub(crate) fn undo_over(
    data_dir: &Path,
    undoer: Undoer,
    started_at: Option<i64>,
    names: Names,
    landings: &[PathBuf],
) -> Undo {
    Undo {
        undoer: Some(undoer),
        index: CrossIndex::open(data_dir, &landings.iter().cloned().collect()),
        names,
        started_at,
    }
}

/// Restore `paths` of `record` (empty = every file) under `root`, the Git
/// work tree the record's repo-relative paths resolve against. `later` are
/// the chat's other records; the ones settled after `record` feed the
/// overlap report. With `dry_run` nothing is written.
pub(crate) fn restore(
    root: &Path,
    record: &TurnChangeRecord,
    later: &[TurnChangeRecord],
    paths: &[String],
    dry_run: bool,
    undo: &Undo,
) -> Result<TurnRestoreReply, String> {
    let mut changes: Vec<&TurnFileChange> = Vec::new();
    if paths.is_empty() {
        changes.extend(record.files.iter());
    } else {
        for path in paths {
            let change = record
                .files
                .iter()
                .find(|file| &file.path == path)
                .ok_or_else(|| format!("{path} is not part of that turn's changes"))?;
            changes.push(change);
        }
    }
    let root = root
        .canonicalize()
        .map_err(|error| format!("{}: {error}", root.display()))?;

    let touched: BTreeSet<&str> = changes
        .iter()
        .flat_map(|change| [Some(change.path.as_str()), change.old_path.as_deref()])
        .flatten()
        .collect();
    let mut later: Vec<&TurnChangeRecord> = later
        .iter()
        .filter(|other| {
            other.message_id != record.message_id && other.settled_at > record.settled_at
        })
        .collect();
    later.sort_by_key(|other| other.settled_at);
    let mut overlaps = Vec::new();
    let mut overlapped: BTreeSet<&str> = BTreeSet::new();
    for other in later {
        let shared: BTreeSet<&str> = other
            .files
            .iter()
            .flat_map(|file| [Some(file.path.as_str()), file.old_path.as_deref()])
            .flatten()
            .filter(|path| touched.contains(path))
            .collect();
        if shared.is_empty() {
            continue;
        }
        overlapped.extend(shared.iter().copied());
        overlaps.push(TurnRestoreOverlap {
            message_id: other.message_id.clone(),
            paths: shared.into_iter().map(str::to_string).collect(),
        });
    }

    let settled_at = record.settled_at.timestamp_millis();
    let prepared: Vec<(&TurnFileChange, PreparedRestore<'_>)> = changes
        .into_iter()
        .map(|change| {
            let is_overlapped = overlapped.contains(change.path.as_str())
                || change
                    .old_path
                    .as_deref()
                    .is_some_and(|path| overlapped.contains(path));
            let entry = match record.content_for(&change.path) {
                Some(content) => {
                    validate_file(&root, change, content, is_overlapped, undo, settled_at)
                }
                None => PreparedRestore::Done(refused(TurnRestoreRefusal::Io {
                    message: "no stored content for this file".into(),
                })),
            };
            (change, entry)
        })
        .collect();
    // A mixed-write refusal blocks the whole restore before anything is
    // written or deleted, on both dry run and confirm so neither reports
    // files as restored when the cut cannot land cleanly.
    let mixed_path = prepared.iter().find_map(|(change, entry)| {
        matches!(
            entry,
            PreparedRestore::Done(TurnRestoreOutcome::Refused {
                reason: TurnRestoreRefusal::MixedWrites { .. }
            })
        )
        .then_some(change.path.as_str())
    });
    let files = prepared
        .into_iter()
        .map(|(change, entry)| {
            let outcome = match entry {
                PreparedRestore::Done(outcome) => outcome,
                PreparedRestore::Ready {
                    dest,
                    source,
                    old_text,
                } => {
                    if let Some(mixed) = mixed_path {
                        refused(TurnRestoreRefusal::Io {
                            message: format!("not restored: {mixed} has mixed writes"),
                        })
                    } else if dry_run {
                        TurnRestoreOutcome::Restored
                    } else {
                        apply_file(&dest, source.as_deref(), old_text)
                    }
                }
            };
            // A file the content check refused names who moved it, when a
            // record does — the path, or the old path of a rename.
            let moved = matches!(
                &outcome,
                TurnRestoreOutcome::Refused {
                    reason: TurnRestoreRefusal::Conflict | TurnRestoreRefusal::LaterTurn
                }
            );
            let by = moved
                .then(|| landing_of(&root, &change.path))
                .flatten()
                .and_then(|path| undo.last_writer(Some(&path)));
            TurnRestoreFile {
                path: change.path.clone(),
                outcome,
                by,
            }
        })
        .collect();
    Ok(TurnRestoreReply { files, overlaps })
}

/// The canonical path a record path lands on, as the write guard keys its
/// records; `None` when it cannot be resolved (the file's own refusal
/// names the reason).
fn landing_of(root: &Path, relative: &str) -> Option<PathBuf> {
    let target = safe_target(root, relative)?;
    crate::tools::resolve_landing(&target).ok()
}

fn refused(reason: TurnRestoreRefusal) -> TurnRestoreOutcome {
    TurnRestoreOutcome::Refused { reason }
}

enum PreparedRestore<'a> {
    Ready {
        dest: PathBuf,
        source: Option<PathBuf>,
        old_text: Option<&'a str>,
    },
    Done(TurnRestoreOutcome),
}

fn validate_file<'a>(
    root: &Path,
    change: &TurnFileChange,
    content: &'a TurnFileContent,
    overlapped: bool,
    undo: &Undo,
    settled_at: i64,
) -> PreparedRestore<'a> {
    if content.truncated {
        return PreparedRestore::Done(refused(TurnRestoreRefusal::Truncated));
    }
    if content.binary || change.binary {
        return PreparedRestore::Done(refused(TurnRestoreRefusal::Binary));
    }
    // The stored text is lossy for non-UTF-8 sources; writing it back
    // would corrupt the file, so it must hash to the original bytes.
    let text_matches_hash = match (&content.old_text, &content.old_content_hash) {
        (Some(text), Some(hash)) => &sha256_hex(text.as_bytes()) == hash,
        (None, None) => true,
        _ => false,
    };
    if !text_matches_hash {
        return PreparedRestore::Done(refused(TurnRestoreRefusal::LossyText));
    }

    let Some(dest) = safe_target(root, &content.path) else {
        return PreparedRestore::Done(refused(TurnRestoreRefusal::UnsafePath));
    };
    let source = match (change.status, change.old_path.as_deref()) {
        (TurnFileChangeStatus::Renamed, Some(old_path)) => match safe_target(root, old_path) {
            Some(path) => Some(path),
            None => return PreparedRestore::Done(refused(TurnRestoreRefusal::UnsafePath)),
        },
        _ => None,
    };

    let current = |path: &Path| -> Result<Option<String>, TurnRestoreOutcome> {
        match std::fs::read(path) {
            Ok(bytes) => Ok(Some(sha256_hex(&bytes))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(refused(TurnRestoreRefusal::Io {
                message: format!("{}: {error}", path.display()),
            })),
        }
    };
    let dest_hash = match current(&dest) {
        Ok(hash) => hash,
        Err(outcome) => return PreparedRestore::Done(outcome),
    };
    let old_hash = &content.old_content_hash;
    let new_hash = &content.new_content_hash;

    let (already, writable) = match &source {
        // A rename restores to: the old path holds the old content and the
        // new path is gone.
        Some(source) => {
            let source_hash = match current(source) {
                Ok(hash) => hash,
                Err(outcome) => return PreparedRestore::Done(outcome),
            };
            (
                dest_hash.is_none() && &source_hash == old_hash,
                &dest_hash == new_hash && (source_hash.is_none() || &source_hash == old_hash),
            )
        }
        None => (&dest_hash == old_hash, &dest_hash == new_hash),
    };
    if already {
        return PreparedRestore::Done(TurnRestoreOutcome::AlreadyRestored);
    }
    if !writable {
        return PreparedRestore::Done(refused(if overlapped {
            TurnRestoreRefusal::LaterTurn
        } else {
            TurnRestoreRefusal::Conflict
        }));
    }
    // The disk still holds what the record shows — and something else
    // wrote it in between: putting the before side back would erase that.
    // Check a rename's old path too because restoring writes there.
    let mixed_by = undo
        .mixed(landing_of(root, &content.path).as_deref(), settled_at)
        .or_else(|| {
            source.as_ref().and_then(|_| {
                let old_path = change.old_path.as_deref()?;
                undo.mixed(landing_of(root, old_path).as_deref(), settled_at)
            })
        });
    if let Some(by) = mixed_by {
        return PreparedRestore::Done(refused(TurnRestoreRefusal::MixedWrites { by }));
    }
    PreparedRestore::Ready {
        dest,
        source,
        old_text: content.old_text.as_deref(),
    }
}

fn apply_file(dest: &Path, source: Option<&Path>, old_text: Option<&str>) -> TurnRestoreOutcome {
    let result = match (source, old_text) {
        (Some(source), Some(text)) => {
            write_atomic(source, text.as_bytes()).and_then(|()| std::fs::remove_file(dest))
        }
        (None, Some(text)) => write_atomic(dest, text.as_bytes()),
        (_, None) => match std::fs::remove_file(dest) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        },
    };
    match result {
        Ok(()) => TurnRestoreOutcome::Restored,
        Err(error) => refused(TurnRestoreRefusal::Io {
            message: error.to_string(),
        }),
    }
}

/// `root` joined with a record path, or `None` when the path could leave
/// the work tree: non-normal components, `.git`, a symlinked target, or an
/// existing ancestor that canonicalizes outside the root.
pub(crate) fn safe_target(root: &Path, relative: &str) -> Option<PathBuf> {
    // The root may arrive in any of the platform's spellings — a crash
    // journal's canonicalized workdir carries Windows's verbatim prefix —
    // unwrap it so the containment check below compares like with like.
    let root = crate::tools::strip_verbatim(root.to_path_buf());
    let relative = Path::new(relative);
    let mut clean = PathBuf::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) if part != ".git" => clean.push(part),
            _ => return None,
        }
    }
    if clean.as_os_str().is_empty() {
        return None;
    }
    let target = root.join(&clean);
    if std::fs::symlink_metadata(&target).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return None;
    }
    let ancestor = target.ancestors().find(|path| path.exists())?;
    // Strip Windows's verbatim prefix first: `\\?\C:\…` and `C:\…` parse to
    // different prefix components, so the containment check would refuse
    // every target otherwise.
    let ancestor = ancestor
        .canonicalize()
        .ok()
        .map(crate::tools::strip_verbatim)?;
    ancestor.starts_with(root).then_some(target)
}

/// Write via a sibling temp file + rename so a crash never leaves a
/// half-written file, keeping the target's permissions when it exists.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().expect("target has a parent");
    std::fs::create_dir_all(parent)?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temp = parent.join(format!(".{name}.holt-restore-{}", uuid::Uuid::new_v4()));
    let result = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        if let Ok(meta) = std::fs::metadata(path) {
            std::fs::set_permissions(&temp, meta.permissions())?;
        }
        retry_transient_fs(|| std::fs::rename(&temp, path))?;
        crate::store::sync_dir(parent)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

/// Windows transient sharing (`ERROR_SHARING_VIOLATION` = 32) or memory-mapped
/// section (`ERROR_USER_MAPPED_FILE` = 1224) errors observed while background
/// readers (`libgit2`'s `MapViewOfFile` or OS indexers) release handles.
pub(crate) fn is_windows_transient_lock(error: &std::io::Error) -> bool {
    cfg!(windows) && matches!(error.raw_os_error(), Some(32 | 1224))
}

/// Bounded retry for [`is_windows_transient_lock`] on file operations against
/// workspace targets; passes every other error and platform through on the
/// first try.
pub(crate) fn retry_transient_fs<T>(
    mut op: impl FnMut() -> std::io::Result<T>,
) -> std::io::Result<T> {
    retry_until(
        is_windows_transient_lock,
        std::time::Instant::now() + std::time::Duration::from_secs(2),
        || std::thread::sleep(std::time::Duration::from_millis(10)),
        &mut op,
    )
}

fn retry_until<T>(
    is_retryable: impl Fn(&std::io::Error) -> bool,
    deadline: std::time::Instant,
    mut pause: impl FnMut(),
    op: &mut impl FnMut() -> std::io::Result<T>,
) -> std::io::Result<T> {
    loop {
        match op() {
            Err(error) if is_retryable(&error) && std::time::Instant::now() < deadline => {
                pause();
            }
            other => return other,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::orchestration::cross_writes::CrossIndex;
    use crate::orchestration::writes::{WriteCoordinator, WriteGuard};
    use chrono::{Duration, Utc};

    fn hash(text: &str) -> Option<String> {
        Some(sha256_hex(text.as_bytes()))
    }

    fn change(path: &str, status: TurnFileChangeStatus, old_path: Option<&str>) -> TurnFileChange {
        TurnFileChange {
            path: path.into(),
            old_path: old_path.map(str::to_string),
            status,
            additions: 1,
            deletions: 1,
            binary: false,
        }
    }

    fn content(path: &str, old: Option<&str>, new: Option<&str>) -> TurnFileContent {
        TurnFileContent {
            path: path.into(),
            old_text: old.map(str::to_string),
            new_text: new.map(str::to_string),
            old_content_hash: old.and_then(hash),
            new_content_hash: new.and_then(hash),
            binary: false,
            truncated: false,
        }
    }

    fn record(message_id: &str, files: Vec<(TurnFileChange, TurnFileContent)>) -> TurnChangeRecord {
        TurnChangeRecord {
            message_id: message_id.into(),
            cwd: "/repo".into(),
            files: files.iter().map(|(change, _)| change.clone()).collect(),
            additions: 0,
            deletions: 0,
            truncated: false,
            settled_at: Utc::now(),
            content: files.into_iter().map(|(_, content)| content).collect(),
        }
    }

    fn tempdir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("holt-turn-restore-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn outcome(reply: &TurnRestoreReply, path: &str) -> TurnRestoreOutcome {
        reply
            .files
            .iter()
            .find(|file| file.path == path)
            .unwrap()
            .outcome
            .clone()
    }

    #[test]
    fn modified_added_and_deleted_files_restore_and_repeat_is_idempotent() {
        let dir = tempdir();
        std::fs::write(dir.join("m.txt"), "new\n").unwrap();
        std::fs::write(dir.join("a.txt"), "created\n").unwrap();
        let rec = record(
            "m-1",
            vec![
                (
                    change("m.txt", TurnFileChangeStatus::Modified, None),
                    content("m.txt", Some("old\n"), Some("new\n")),
                ),
                (
                    change("a.txt", TurnFileChangeStatus::Added, None),
                    content("a.txt", None, Some("created\n")),
                ),
                (
                    change("gone/d.txt", TurnFileChangeStatus::Deleted, None),
                    content("gone/d.txt", Some("kept\n"), None),
                ),
            ],
        );

        let dry = restore(&dir, &rec, &[], &[], true, &Undo::default()).unwrap();
        assert_eq!(outcome(&dry, "m.txt"), TurnRestoreOutcome::Restored);
        assert_eq!(std::fs::read_to_string(dir.join("m.txt")).unwrap(), "new\n");

        let reply = restore(&dir, &rec, &[], &[], false, &Undo::default()).unwrap();
        for path in ["m.txt", "a.txt", "gone/d.txt"] {
            assert_eq!(
                outcome(&reply, path),
                TurnRestoreOutcome::Restored,
                "{path}"
            );
        }
        assert_eq!(std::fs::read_to_string(dir.join("m.txt")).unwrap(), "old\n");
        assert!(!dir.join("a.txt").exists());
        assert_eq!(
            std::fs::read_to_string(dir.join("gone/d.txt")).unwrap(),
            "kept\n"
        );

        let again = restore(&dir, &rec, &[], &[], false, &Undo::default()).unwrap();
        for file in &again.files {
            assert_eq!(file.outcome, TurnRestoreOutcome::AlreadyRestored);
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_file_edited_after_settlement_is_refused_and_left_alone() {
        let dir = tempdir();
        std::fs::write(dir.join("m.txt"), "hand edited\n").unwrap();
        std::fs::write(dir.join("ok.txt"), "new\n").unwrap();
        let rec = record(
            "m-1",
            vec![
                (
                    change("m.txt", TurnFileChangeStatus::Modified, None),
                    content("m.txt", Some("old\n"), Some("new\n")),
                ),
                (
                    change("ok.txt", TurnFileChangeStatus::Modified, None),
                    content("ok.txt", Some("old\n"), Some("new\n")),
                ),
            ],
        );
        let reply = restore(&dir, &rec, &[], &[], false, &Undo::default()).unwrap();
        assert_eq!(
            outcome(&reply, "m.txt"),
            refused(TurnRestoreRefusal::Conflict)
        );
        assert_eq!(outcome(&reply, "ok.txt"), TurnRestoreOutcome::Restored);
        assert_eq!(
            std::fs::read_to_string(dir.join("m.txt")).unwrap(),
            "hand edited\n"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_rename_moves_the_old_content_back() {
        let dir = tempdir();
        std::fs::write(dir.join("new.txt"), "body\n").unwrap();
        let rec = record(
            "m-1",
            vec![(
                change("new.txt", TurnFileChangeStatus::Renamed, Some("old.txt")),
                content("new.txt", Some("body\n"), Some("body\n")),
            )],
        );
        // Same content on both sides is a pure rename; the hash gate still
        // applies to the destination.
        let reply = restore(&dir, &rec, &[], &[], false, &Undo::default()).unwrap();
        assert_eq!(outcome(&reply, "new.txt"), TurnRestoreOutcome::Restored);
        assert!(!dir.join("new.txt").exists());
        assert_eq!(
            std::fs::read_to_string(dir.join("old.txt")).unwrap(),
            "body\n"
        );
        let again = restore(&dir, &rec, &[], &[], false, &Undo::default()).unwrap();
        assert_eq!(
            outcome(&again, "new.txt"),
            TurnRestoreOutcome::AlreadyRestored
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn truncated_binary_lossy_and_unsafe_records_are_refused() {
        let dir = tempdir();
        std::fs::write(dir.join("t.txt"), "new\n").unwrap();
        let mut truncated = content("t.txt", Some("old\n"), Some("new\n"));
        truncated.truncated = true;
        let mut binary = content("b.bin", None, Some("x"));
        binary.binary = true;
        let mut lossy = content("l.txt", Some("old\n"), Some("new\n"));
        lossy.old_content_hash = Some("not-the-hash-of-the-lossy-text".into());
        std::fs::write(dir.join("l.txt"), "new\n").unwrap();
        let rec = record(
            "m-1",
            vec![
                (
                    change("t.txt", TurnFileChangeStatus::Modified, None),
                    truncated,
                ),
                (
                    change("b.bin", TurnFileChangeStatus::Modified, None),
                    binary,
                ),
                (change("l.txt", TurnFileChangeStatus::Modified, None), lossy),
                (
                    change("../escape.txt", TurnFileChangeStatus::Added, None),
                    content("../escape.txt", None, Some("x")),
                ),
                (
                    change(".git/config", TurnFileChangeStatus::Modified, None),
                    content(".git/config", Some("a"), Some("b")),
                ),
            ],
        );
        let reply = restore(&dir, &rec, &[], &[], false, &Undo::default()).unwrap();
        assert_eq!(
            outcome(&reply, "t.txt"),
            refused(TurnRestoreRefusal::Truncated)
        );
        assert_eq!(
            outcome(&reply, "b.bin"),
            refused(TurnRestoreRefusal::Binary)
        );
        assert_eq!(
            outcome(&reply, "l.txt"),
            refused(TurnRestoreRefusal::LossyText)
        );
        assert_eq!(
            outcome(&reply, "../escape.txt"),
            refused(TurnRestoreRefusal::UnsafePath)
        );
        assert_eq!(
            outcome(&reply, ".git/config"),
            refused(TurnRestoreRefusal::UnsafePath)
        );
        assert_eq!(std::fs::read_to_string(dir.join("t.txt")).unwrap(), "new\n");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_later_turn_touching_the_file_is_reported_and_names_the_refusal() {
        let dir = tempdir();
        std::fs::write(dir.join("m.txt"), "later\n").unwrap();
        let first = record(
            "m-1",
            vec![(
                change("m.txt", TurnFileChangeStatus::Modified, None),
                content("m.txt", Some("old\n"), Some("new\n")),
            )],
        );
        let mut second = record(
            "m-2",
            vec![(
                change("m.txt", TurnFileChangeStatus::Modified, None),
                content("m.txt", Some("new\n"), Some("later\n")),
            )],
        );
        second.settled_at = first.settled_at + Duration::seconds(5);

        let reply = restore(
            &dir,
            &first,
            &[first.clone(), second],
            &[],
            false,
            &Undo::default(),
        )
        .unwrap();
        assert_eq!(
            outcome(&reply, "m.txt"),
            refused(TurnRestoreRefusal::LaterTurn)
        );
        assert_eq!(reply.overlaps.len(), 1);
        assert_eq!(reply.overlaps[0].message_id, "m-2");
        assert_eq!(reply.overlaps[0].paths, vec!["m.txt".to_string()]);
        assert_eq!(
            std::fs::read_to_string(dir.join("m.txt")).unwrap(),
            "later\n"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A record whose new side is `new` — the settle-time file, whoever
    /// wrote it last.
    fn settled_after(message_id: &str, path: &str, old: &str, new: &str) -> TurnChangeRecord {
        record(
            message_id,
            vec![(
                change(path, TurnFileChangeStatus::Modified, None),
                content(path, Some(old), Some(new)),
            )],
        )
    }

    /// A task's write on `path`, recorded the way the engine records one:
    /// a write guard over its own coordinator.
    async fn task_writes(coordinator: &Arc<WriteCoordinator>, path: &Path, text: &str) {
        let guard = WriteGuard::with(
            Arc::clone(coordinator),
            crate::orchestration::writes::Writer::Task {
                root_chat_id: "chat-1".into(),
                task_id: "task-1".into(),
            },
            "run-1",
            path.parent().expect("a parent"),
            None,
        );
        guard
            .write(path, "write", "w", async {
                std::fs::write(path, text).map_err(|error| error.to_string())
            })
            .await
            .expect("the task's write lands");
    }

    fn undo_of(
        coordinator: &Arc<WriteCoordinator>,
        dir: &Path,
        rec: &TurnChangeRecord,
        started_at: i64,
    ) -> Undo {
        let root = dir.canonicalize().expect("the canonical root");
        let paths = std::collections::HashSet::from([
            landing_of(&root, &rec.files[0].path).expect("the file's landing path")
        ]);
        Undo {
            undoer: Some(Undoer::Chat {
                chat_id: "chat-1".into(),
            }),
            index: CrossIndex::over(Arc::clone(coordinator), &dir.join("data"), &paths),
            names: Names::default(),
            started_at: Some(started_at),
        }
    }

    /// The disk holds what the record shows, and a task wrote the file
    /// during the Turn: the restore would erase the task's change without
    /// the content check ever seeing it, so the file is refused as mixed,
    /// naming the task.
    #[tokio::test]
    async fn a_write_another_executor_landed_during_the_turn_refuses_the_file_as_mixed() {
        let dir = tempdir();
        let coordinator = Arc::new(WriteCoordinator::default());
        let file = dir.join("m.txt");
        task_writes(&coordinator, &file, "theirs\n").await;
        let rec = settled_after("m-1", "m.txt", "old\n", "theirs\n");
        let landed = chrono::Utc::now().timestamp_millis();

        let undo = undo_of(&coordinator, &dir, &rec, landed - 60_000);
        let reply = restore(&dir, &rec, &[], &[], false, &undo).unwrap();
        assert_eq!(
            outcome(&reply, "m.txt"),
            TurnRestoreOutcome::Refused {
                reason: TurnRestoreRefusal::MixedWrites {
                    by: UndoWriter::Task {
                        task_id: "task-1".into(),
                        title: None,
                    },
                },
            }
        );
        assert_eq!(
            reply.files[0].by, None,
            "a mixed refusal names the writer in its reason"
        );
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "theirs\n",
            "nothing was written"
        );

        // A dry run reports the same, and writes the same nothing.
        let dry = restore(&dir, &rec, &[], &[], true, &undo).unwrap();
        assert_eq!(outcome(&dry, "m.txt"), outcome(&reply, "m.txt"));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A write that landed before the Turn started is in the record's
    /// before side: restoring gives the task's own content back.
    #[tokio::test]
    async fn a_write_before_the_turn_is_restored_not_refused() {
        let dir = tempdir();
        let coordinator = Arc::new(WriteCoordinator::default());
        let file = dir.join("m.txt");
        task_writes(&coordinator, &file, "old\n").await;
        let landed = chrono::Utc::now().timestamp_millis();
        let rec = settled_after("m-1", "m.txt", "old\n", "mine\n");
        std::fs::write(&file, "mine\n").unwrap();

        let undo = undo_of(&coordinator, &dir, &rec, landed + 1);
        let reply = restore(&dir, &rec, &[], &[], false, &undo).unwrap();
        assert_eq!(outcome(&reply, "m.txt"), TurnRestoreOutcome::Restored);
        assert_eq!(reply.files[0].by, None);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "old\n");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A file that moved on after the Turn is refused as before — and the
    /// refusal names who wrote it last when a record does.
    #[tokio::test]
    async fn a_file_a_task_moved_on_after_the_turn_names_the_task() {
        let dir = tempdir();
        let coordinator = Arc::new(WriteCoordinator::default());
        let file = dir.join("m.txt");
        std::fs::write(&file, "mine\n").unwrap();
        let rec = settled_after("m-1", "m.txt", "old\n", "mine\n");
        let landed = chrono::Utc::now().timestamp_millis();
        task_writes(&coordinator, &file, "theirs\n").await;

        let undo = undo_of(&coordinator, &dir, &rec, landed - 60_000);
        let reply = restore(&dir, &rec, &[], &[], false, &undo).unwrap();
        assert_eq!(
            reply.files[0],
            TurnRestoreFile {
                path: "m.txt".into(),
                outcome: TurnRestoreOutcome::Refused {
                    reason: TurnRestoreRefusal::Conflict,
                },
                by: Some(UndoWriter::Task {
                    task_id: "task-1".into(),
                    title: None,
                }),
            }
        );
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "theirs\n",
            "nothing was written"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_path_outside_the_record_is_a_request_error() {
        let dir = tempdir();
        let rec = record("m-1", Vec::new());
        assert!(
            restore(
                &dir,
                &rec,
                &[],
                &["nope.txt".into()],
                false,
                &Undo::default()
            )
            .is_err()
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn retry_until_retries_transient_errors_until_success_and_stops_at_deadline() {
        let mut attempts = 0;
        let result = retry_until(
            |err| err.kind() == std::io::ErrorKind::WouldBlock,
            std::time::Instant::now() + std::time::Duration::from_secs(1),
            || {},
            &mut || {
                attempts += 1;
                if attempts < 3 {
                    Err(std::io::Error::new(std::io::ErrorKind::WouldBlock, "busy"))
                } else {
                    Ok(42)
                }
            },
        );
        assert_eq!(result.unwrap(), 42);
        assert_eq!(attempts, 3);

        let mut immediate = 0;
        let non_retryable = retry_until(
            |err| err.kind() == std::io::ErrorKind::WouldBlock,
            std::time::Instant::now() + std::time::Duration::from_secs(1),
            || panic!("non-retryable error must not sleep"),
            &mut || {
                immediate += 1;
                Err::<(), _>(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "real error",
                ))
            },
        );
        assert_eq!(immediate, 1);
        assert_eq!(
            non_retryable.unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );

        let mut expired_attempts = 0;
        let expired = retry_until(
            |err| err.kind() == std::io::ErrorKind::WouldBlock,
            std::time::Instant::now(),
            || panic!("expired deadline must not sleep"),
            &mut || {
                expired_attempts += 1;
                Err::<(), _>(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "still busy",
                ))
            },
        );
        assert_eq!(expired_attempts, 1);
        assert_eq!(expired.unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    }

    #[tokio::test]
    async fn a_mixed_file_blocks_all_other_files_in_the_restore() {
        let dir = tempdir();
        let coordinator = Arc::new(WriteCoordinator::default());
        let clean_file = dir.join("clean.txt");
        let mixed_file = dir.join("mixed.txt");
        std::fs::write(&clean_file, "new\n").unwrap();
        task_writes(&coordinator, &mixed_file, "theirs\n").await;
        let rec = record(
            "m-1",
            vec![
                (
                    change("clean.txt", TurnFileChangeStatus::Modified, None),
                    content("clean.txt", Some("old\n"), Some("new\n")),
                ),
                (
                    change("mixed.txt", TurnFileChangeStatus::Modified, None),
                    content("mixed.txt", Some("old\n"), Some("theirs\n")),
                ),
            ],
        );
        let root = dir.canonicalize().expect("the canonical root");
        let paths = std::collections::HashSet::from([
            landing_of(&root, "clean.txt").expect("clean landing"),
            landing_of(&root, "mixed.txt").expect("mixed landing"),
        ]);
        let undo = Undo {
            undoer: Some(Undoer::Chat {
                chat_id: "chat-1".into(),
            }),
            index: CrossIndex::over(Arc::clone(&coordinator), &dir.join("data"), &paths),
            names: Names::default(),
            started_at: Some(chrono::Utc::now().timestamp_millis() - 60_000),
        };

        let expected_mixed = TurnRestoreOutcome::Refused {
            reason: TurnRestoreRefusal::MixedWrites {
                by: UndoWriter::Task {
                    task_id: "task-1".into(),
                    title: None,
                },
            },
        };
        let dry = restore(&dir, &rec, &[], &[], true, &undo).unwrap();
        assert_eq!(outcome(&dry, "mixed.txt"), expected_mixed);
        assert!(matches!(
            outcome(&dry, "clean.txt"),
            TurnRestoreOutcome::Refused {
                reason: TurnRestoreRefusal::Io { .. }
            }
        ));

        let reply = restore(&dir, &rec, &[], &[], false, &undo).unwrap();
        assert_eq!(outcome(&reply, "mixed.txt"), expected_mixed);
        assert!(matches!(
            outcome(&reply, "clean.txt"),
            TurnRestoreOutcome::Refused {
                reason: TurnRestoreRefusal::Io { .. }
            }
        ));
        assert_eq!(std::fs::read_to_string(&clean_file).unwrap(), "new\n");
        assert_eq!(std::fs::read_to_string(&mixed_file).unwrap(), "theirs\n");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn a_renamed_files_old_path_mixed_write_refuses_both_confirm_and_dry_run() {
        let dir = tempdir();
        let coordinator = Arc::new(WriteCoordinator::default());
        let old_file = dir.join("old.txt");
        let new_file = dir.join("new.txt");
        std::fs::write(&new_file, "body\n").unwrap();
        task_writes(&coordinator, &old_file, "body\n").await;
        let rec = record(
            "m-1",
            vec![(
                change("new.txt", TurnFileChangeStatus::Renamed, Some("old.txt")),
                content("new.txt", Some("body\n"), Some("body\n")),
            )],
        );
        let root = dir.canonicalize().expect("the canonical root");
        let paths = std::collections::HashSet::from([
            landing_of(&root, "old.txt").expect("old landing"),
            landing_of(&root, "new.txt").expect("new landing"),
        ]);
        let undo = Undo {
            undoer: Some(Undoer::Chat {
                chat_id: "chat-1".into(),
            }),
            index: CrossIndex::over(Arc::clone(&coordinator), &dir.join("data"), &paths),
            names: Names::default(),
            started_at: Some(chrono::Utc::now().timestamp_millis() - 60_000),
        };
        let expected = TurnRestoreOutcome::Refused {
            reason: TurnRestoreRefusal::MixedWrites {
                by: UndoWriter::Task {
                    task_id: "task-1".into(),
                    title: None,
                },
            },
        };
        let dry = restore(&dir, &rec, &[], &[], true, &undo).unwrap();
        assert_eq!(outcome(&dry, "new.txt"), expected);
        let reply = restore(&dir, &rec, &[], &[], false, &undo).unwrap();
        assert_eq!(outcome(&reply, "new.txt"), expected);
        assert!(new_file.exists());
        assert_eq!(std::fs::read_to_string(&old_file).unwrap(), "body\n");
        std::fs::remove_dir_all(&dir).ok();
    }
}
