//! Live checkout-diff awareness for git spaces: the `WatchCheckoutDiffs`
//! stream (spec: git-capability issue 03).
//!
//! One shared watcher per watched checkout roots its `notify` watcher at the
//! space root (which covers `.git/HEAD`) with debouncing. Arming — both
//! creating the watcher and attaching a root — blocks its caller (the macOS
//! backend waits for the watcher's private runloop thread, which under load
//! can take seconds), so every notify call runs on the blocking pool and the
//! watch loop keeps ticking meanwhile; roots poll at 2 s until their attach
//! lands. Roots whose attach fails keep the polling fallback. Watching starts
//! with the first subscriber and stops with the last. A subscribe first
//! emits a full snapshot of every watched checkout, then one frame per
//! checkout change — only when that checkout's content checksum or head
//! identity (branch, HEAD sha) moved, never for a re-capture that only
//! stamped a new `updated_at`. A checkout that stops being readable — its
//! directory moved away, its `.git` removed — is retired once a second read
//! confirms it: the stream then carries a replace-all list of what remains,
//! and nothing for that checkout again until it reads.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use futures::StreamExt;
use holt_proto::{CheckoutDiff, DiffFileSummary, Space};
use notify::Watcher as _;
use tokio::sync::broadcast;

use crate::git::Git;

/// Quiet period a watched checkout must stay silent for before its change
/// fires — long enough to swallow an editor's write-temp-then-rename churn,
/// short enough to feel live.
const DEBOUNCE_QUIET: Duration = Duration::from_millis(200);

/// Poll cadence for roots without a working fs watcher.
const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// How long a checkout that failed one capture waits for the read that
/// decides whether it is really gone.
const GONE_CONFIRM: Duration = Duration::from_millis(600);

/// Debounce for one watched checkout: events keep pushing the deadline out;
/// the change fires on the first tick past the deadline. Pure — all time is
/// injected, so the state machine is unit-testable without sleeps.
#[derive(Debug, Default)]
pub(crate) struct Debounce {
    deadline: Option<Instant>,
}

impl Debounce {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// An fs event arrived: (re)arm the quiet deadline.
    pub(crate) fn event(&mut self, now: Instant) {
        self.deadline = Some(now + DEBOUNCE_QUIET);
    }

    /// Clock tick: fires `true` exactly once, when the quiet period has
    /// fully elapsed since the last event.
    pub(crate) fn tick(&mut self, now: Instant) -> bool {
        match self.deadline {
            Some(deadline) if now >= deadline => {
                self.deadline = None;
                true
            }
            _ => false,
        }
    }
}

struct WatchState {
    subscribers: usize,
    cancel: Option<tokio_util::sync::CancellationToken>,
    frames: broadcast::Sender<serde_json::Value>,
}

/// Shared hub behind `WatchCheckoutDiffs`. Cloned into every subscriber
/// stream; the watch task runs while any subscriber lives.
pub(crate) struct WatchHub {
    git: Git,
    device_id: String,
    spaces: Arc<std::sync::RwLock<Vec<Space>>>,
    spaces_tx: tokio::sync::watch::Receiver<serde_json::Value>,
    state: Mutex<WatchState>,
}

/// Decrements the subscriber count on drop; the last one out stops the
/// watch task.
struct SubscriberGuard {
    hub: Arc<WatchHub>,
}

impl Drop for SubscriberGuard {
    fn drop(&mut self) {
        let mut state = self.hub.state.lock().unwrap_or_else(|e| e.into_inner());
        state.subscribers = state.subscribers.saturating_sub(1);
        if state.subscribers == 0
            && let Some(cancel) = state.cancel.take()
        {
            cancel.cancel();
        }
    }
}

/// One watched checkout.
struct Watched {
    root: PathBuf,
    debounce: Debounce,
    /// Poll deadline while no fs watcher covers this root — from insert
    /// until the root's attach lands (or forever, when it fails).
    poll_due: Option<Instant>,
    /// The fs watcher covers this root; only a plan pass re-arms it.
    watching: bool,
    /// Key of the last emitted frame — frames fire only when it changes,
    /// and `None` means the stream does not carry this checkout.
    last_frame: Option<FrameKey>,
    /// Set when a carried checkout's capture failed: the deadline of the
    /// deciding second read (see [`fold_recompute`]).
    confirm_due: Option<Instant>,
}

/// What the watch treats as "this checkout changed": the content checksum,
/// the head identity, and the summaries the capped patch cannot speak for.
/// None of the three covers the others. A same-commit switch (`git switch
/// -c`, a sibling branch sitting at HEAD, `git switch --detach HEAD`)
/// rewrites `.git/HEAD` but neither the patch nor HEAD's sha. A file added
/// past the patch cap — one sorting after a change big enough to fill it —
/// leaves the capped patch byte-for-byte the same while the file summaries
/// and the totals move. Either way the checksum alone would swallow the
/// frame and leave a label or a count reading the previous state. The
/// checksum itself stays content-only: it keys parsing and staleness, which
/// a renamed HEAD or an unseen file does not move.
#[derive(Debug, Clone, PartialEq)]
struct FrameKey {
    checksum: String,
    branch: Option<String>,
    head_sha: Option<String>,
    files: Vec<DiffFileSummary>,
    additions: u32,
    deletions: u32,
    truncated: bool,
}

impl FrameKey {
    fn of(diff: &CheckoutDiff) -> Self {
        Self {
            checksum: diff.checksum.clone(),
            branch: diff.branch.clone(),
            head_sha: diff.head_sha.clone(),
            files: diff.files.clone(),
            additions: diff.additions,
            deletions: diff.deletions,
            truncated: diff.truncated,
        }
    }
}

/// Fold a capture the replace-all list is about to publish into the
/// checkout's bookkeeping. The list makes it the checkout's last frame,
/// whatever the checkout's own recompute path last sent: its disk state may
/// have moved since, with the event still inside its debounce. Pure.
fn fold_snapshot(entry: &mut Watched, diff: &CheckoutDiff) {
    entry.last_frame = Some(FrameKey::of(diff));
    entry.confirm_due = None;
}

/// What one recompute of a checkout concluded.
#[derive(Debug, PartialEq, Eq)]
enum Recompute {
    /// Same content and identity as the last frame — nothing to send.
    Unchanged,
    /// Content, identity or a summary moved: the capture goes out as a frame.
    Emit,
    /// The capture failed on a checkout the stream still carries: schedule
    /// the deciding read, send nothing yet.
    Recheck,
    /// The capture failed again by the scheduled read: the checkout is gone,
    /// and every consumer must drop its last frame.
    Retire,
}

/// Fold one recompute's capture into the checkout's bookkeeping. Pure — all
/// time is injected. A failed capture retires nothing on its own: a
/// repository can be mid-operation for one read. The second failure, at or
/// past the deadline the first one set, retires the checkout; a success
/// before that keeps the last frame standing. A checkout that was never
/// carried stays that way until a capture succeeds.
fn fold_recompute(entry: &mut Watched, captured: Option<&CheckoutDiff>, now: Instant) -> Recompute {
    let Some(diff) = captured else {
        let confirming = entry.confirm_due.is_some_and(|due| now >= due);
        entry.confirm_due = None;
        if confirming && entry.last_frame.take().is_some() {
            // Queued again so a checkout that comes back is picked up even
            // if nothing under its root fires an event.
            entry.confirm_due = Some(now + GONE_CONFIRM);
            return Recompute::Retire;
        }
        if entry.last_frame.is_some() {
            entry.confirm_due = Some(now + GONE_CONFIRM);
            return Recompute::Recheck;
        }
        return Recompute::Unchanged;
    };
    entry.confirm_due = None;
    let key = FrameKey::of(diff);
    if entry.last_frame.as_ref() == Some(&key) {
        return Recompute::Unchanged;
    }
    entry.last_frame = Some(key);
    Recompute::Emit
}

/// The attach work one sync batch performs, planned on the loop and executed
/// off-thread: drop these roots, attach those.
#[derive(Clone)]
struct SyncBatch {
    removed: Vec<PathBuf>,
    fresh: Vec<PathBuf>,
}

impl WatchHub {
    pub(crate) fn new(
        git: Git,
        device_id: String,
        spaces: Arc<std::sync::RwLock<Vec<Space>>>,
        spaces_tx: tokio::sync::watch::Receiver<serde_json::Value>,
    ) -> Self {
        let (frames, _) = broadcast::channel(64);
        Self {
            git,
            device_id,
            spaces,
            spaces_tx,
            state: Mutex::new(WatchState {
                subscribers: 0,
                cancel: None,
                frames,
            }),
        }
    }

    /// The `WatchCheckoutDiffs` reply: first a full snapshot of every
    /// watched checkout, then one frame per change.
    pub(crate) fn subscribe(self: &Arc<Self>) -> holt_rpc::RpcReply {
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.subscribers += 1;
            if state.subscribers == 1 {
                let cancel = tokio_util::sync::CancellationToken::new();
                state.cancel = Some(cancel.clone());
                tokio::spawn({
                    let hub = self.clone();
                    async move { hub.run(cancel).await }
                });
            }
        }
        let hub = self.clone();
        let guard = SubscriberGuard { hub: self.clone() };
        let frames = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.frames.subscribe()
        };
        // The receiver rides the unfold state (it is not cloneable here), so
        // each poll reuses the same subscription; the guard dies with the
        // stream.
        let stream = futures::stream::unfold(
            (hub, frames, guard, true),
            |(hub, mut frames, guard, first)| async move {
                if first {
                    // Opening snapshot of all watched checkouts (list frame;
                    // the UI folds a full list as a replace-all).
                    let snapshot = hub.snapshot_all().await;
                    let value = serde_json::to_value(&snapshot).ok()?;
                    return Some((value, (hub, frames, guard, false)));
                }
                loop {
                    match frames.recv().await {
                        Ok(value) => return Some((value, (hub, frames, guard, false))),
                        // A slow consumer missed frames: keep the stream
                        // alive — the UI's upsert fold heals on the next
                        // live frame. Only a closed channel ends the stream.
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => return None,
                    }
                }
            },
        );
        holt_rpc::RpcReply::Stream(stream.boxed())
    }

    /// Fresh captures for every git-detected space (failed reads skipped —
    /// a vanished folder must not kill the stream).
    async fn snapshot_all(&self) -> Vec<CheckoutDiff> {
        let mut out = Vec::new();
        for space in git_spaces(&self.spaces) {
            if let Ok(diff) = self.git.working_tree(&space.path, &self.device_id).await {
                out.push(diff);
            }
        }
        out
    }

    /// The replace-all list that withdraws a retired checkout: a fresh
    /// capture of every checkout the map still carries. One that cannot be
    /// read right now leaves the map too, with a re-check queued — the list
    /// the consumers fold and the map's own idea of who is live must agree,
    /// or a checkout dropped by accident could never come back as a frame.
    async fn resnapshot(&self, watched: &mut HashMap<PathBuf, Watched>) -> Vec<CheckoutDiff> {
        let now = Instant::now();
        let mut out = Vec::new();
        for entry in watched.values_mut() {
            if entry.last_frame.is_none() {
                continue;
            }
            match self
                .git
                .working_tree(&entry.root.display().to_string(), &self.device_id)
                .await
            {
                Ok(diff) => {
                    fold_snapshot(entry, &diff);
                    out.push(diff);
                }
                Err(_) => {
                    entry.last_frame = None;
                    entry.confirm_due = Some(now + GONE_CONFIRM);
                }
            }
        }
        out
    }

    /// The watch loop: own the notify watcher, debounce events, poll
    /// uncovered roots, follow space changes, emit frames gated on the
    /// checksum and the head identity, and retire a checkout that stops
    /// being readable.
    async fn run(self: Arc<Self>, cancel: tokio_util::sync::CancellationToken) {
        let mut spaces_rx = self.spaces_tx.clone();
        let frames = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .frames
            .clone();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<notify::Event>(256);
        // Creating the watcher is cheap but still blocking-flavored; keep it
        // off the runtime's thread like every other notify call.
        let watcher = tokio::task::spawn_blocking(move || {
            notify::recommended_watcher(move |result: Result<notify::Event, _>| {
                if let Ok(event) = result {
                    // The callback runs on the watcher's own thread.
                    let _ = event_tx.blocking_send(event);
                }
            })
            .ok()
        })
        .await
        .ok()
        .flatten();
        let watcher = Arc::new(tokio::sync::Mutex::new(watcher));
        // A watcher that cannot be created at all leaves every root on the
        // polling fallback (attach batches return no outcomes then).
        // Every git-detected space starts on the polling fallback: its
        // attach runs in a background batch (the handshake can take
        // seconds), and until the batch lands the polls must not miss.
        let now = Instant::now();
        let mut watched: HashMap<PathBuf, Watched> = git_spaces(&self.spaces)
            .into_iter()
            .map(|space| {
                let root = PathBuf::from(&space.path);
                let entry = Watched {
                    root: root.clone(),
                    debounce: Debounce::new(),
                    poll_due: Some(now + POLL_INTERVAL),
                    watching: false,
                    last_frame: None,
                    confirm_due: None,
                };
                (root, entry)
            })
            .collect();
        // Seed each checkout's last-emitted key so the loop only emits on
        // real changes; the first subscriber's opening list carries the same
        // data, so nothing is lost by not emitting here.
        for entry in watched.values_mut() {
            if let Ok(diff) = self
                .git
                .working_tree(&entry.root.display().to_string(), &self.device_id)
                .await
            {
                entry.last_frame = Some(FrameKey::of(&diff));
            }
        }

        let mut ticker = tokio::time::interval(Duration::from_millis(100));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // One attach batch at a time; `sync_needed` requests the next one.
        let mut sync_needed = true;
        let mut syncing: Option<(SyncBatch, tokio::task::JoinHandle<HashMap<PathBuf, bool>>)> =
            None;
        // Set when a sync batch lands: one recompute pass heals anything the
        // pre-attach polls could not have seen.
        let mut catch_up = false;
        loop {
            // Harvest a finished attach batch without ever waiting on it in
            // the select arms.
            if syncing.as_ref().is_some_and(|(_, job)| job.is_finished()) {
                let (batch, job) = syncing.take().unwrap();
                let outcomes = job.await.unwrap_or_default();
                apply_sync(&mut watched, &batch, &outcomes);
                catch_up = true;
            }
            tokio::select! {
                _ = cancel.cancelled() => break,
                event = event_rx.recv() => {
                    let Some(event) = event else { break };
                    let now = Instant::now();
                    for root in roots_for_event(&watched, &event) {
                        if let Some(entry) = watched.get_mut(&root) {
                            entry.debounce.event(now);
                        }
                    }
                }
                _ = ticker.tick() => {
                    let now = Instant::now();
                    if syncing.is_none() && std::mem::take(&mut sync_needed) {
                        let batch = plan_sync(&watched, &self.spaces);
                        syncing = Some((batch.clone(), spawn_sync(watcher.clone(), batch)));
                    }
                    let recompute_all = std::mem::take(&mut catch_up);
                    let mut retired = false;
                    for entry in watched.values_mut() {
                        let due = recompute_all
                            || entry.debounce.tick(now)
                            || entry.poll_due.is_some_and(|due| now >= due)
                            || entry.confirm_due.is_some_and(|due| now >= due);
                        if !due {
                            continue;
                        }
                        if entry.poll_due.is_some() {
                            entry.poll_due = Some(now + POLL_INTERVAL);
                        }
                        let captured = self
                            .git
                            .working_tree(&entry.root.display().to_string(), &self.device_id)
                            .await
                            .ok();
                        let outcome = fold_recompute(entry, captured.as_ref(), now);
                        match outcome {
                            Recompute::Emit => {
                                if let Some(diff) = captured.as_ref()
                                    && let Ok(value) = serde_json::to_value(diff)
                                {
                                    // No subscribers means Err — nothing to do.
                                    let _ = frames.send(value);
                                }
                            }
                            Recompute::Retire => retired = true,
                            Recompute::Unchanged | Recompute::Recheck => {}
                        }
                    }
                    // A checkout left the stream. There is no tombstone
                    // frame, so its last frame is withdrawn the one way the
                    // contract allows: a replace-all list of what remains.
                    if retired {
                        let list = self.resnapshot(&mut watched).await;
                        if let Ok(value) = serde_json::to_value(&list) {
                            let _ = frames.send(value);
                        }
                    }
                }
                _ = spaces_rx.changed() => {
                    sync_needed = true;
                }
            }
        }
    }
}

/// Plan one attach batch against the current git-detected spaces: roots the
/// map lost, and map entries (existing or not yet present) the fs watcher
/// does not cover yet. Pure map/spaces reading — safe on the loop.
fn plan_sync(
    watched: &HashMap<PathBuf, Watched>,
    spaces: &Arc<std::sync::RwLock<Vec<Space>>>,
) -> SyncBatch {
    let roots: Vec<PathBuf> = git_spaces(spaces)
        .iter()
        .map(|space| PathBuf::from(&space.path))
        .collect();
    let removed: Vec<PathBuf> = watched
        .keys()
        .filter(|root| !roots.contains(root))
        .cloned()
        .collect();
    let fresh: Vec<PathBuf> = roots
        .into_iter()
        .filter(|root| !watched.get(root).is_some_and(|entry| entry.watching))
        .collect();
    SyncBatch { removed, fresh }
}

/// Run one attach batch entirely off the runtime's thread: the shared
/// watcher is taken out of the guard, its `unwatch`/`watch` calls (each a
/// potential blocking handshake on macOS) run on the blocking pool, and the
/// watcher is put back. Returns the attach outcome per fresh root — empty
/// when the watcher is gone entirely, which leaves every root polling.
fn spawn_sync(
    watcher: Arc<tokio::sync::Mutex<Option<notify::RecommendedWatcher>>>,
    batch: SyncBatch,
) -> tokio::task::JoinHandle<HashMap<PathBuf, bool>> {
    tokio::spawn(async move {
        let mut guard = watcher.lock().await;
        let Some(current) = guard.take() else {
            return HashMap::new();
        };
        let job = tokio::task::spawn_blocking(move || {
            let mut current = current;
            for root in &batch.removed {
                let _ = current.unwatch(root);
            }
            let outcomes = batch
                .fresh
                .iter()
                .map(|root| {
                    (
                        root.clone(),
                        current
                            .watch(root, notify::RecursiveMode::Recursive)
                            .is_ok(),
                    )
                })
                .collect::<HashMap<PathBuf, bool>>();
            (current, outcomes)
        });
        match job.await {
            Ok((current, outcomes)) => {
                *guard = Some(current);
                outcomes
            }
            // The batch panicked and took the watcher with it; the guard
            // stays empty and every root keeps polling.
            Err(_) => HashMap::new(),
        }
    })
}

/// Fold a finished batch's outcomes into the map: removed roots drop,
/// fresh roots gain (or lose) fs coverage.
fn apply_sync(
    watched: &mut HashMap<PathBuf, Watched>,
    batch: &SyncBatch,
    outcomes: &HashMap<PathBuf, bool>,
) {
    for root in &batch.removed {
        watched.remove(root);
    }
    for root in &batch.fresh {
        let watching = outcomes.get(root).copied().unwrap_or(false);
        let poll_due = (!watching).then(|| Instant::now() + POLL_INTERVAL);
        match watched.get_mut(root) {
            Some(entry) => {
                entry.watching = watching;
                entry.poll_due = poll_due;
            }
            None => {
                watched.insert(
                    root.clone(),
                    Watched {
                        root: root.clone(),
                        debounce: Debounce::new(),
                        poll_due,
                        watching,
                        last_frame: None,
                        confirm_due: None,
                    },
                );
            }
        }
    }
}

fn git_spaces(spaces: &Arc<std::sync::RwLock<Vec<Space>>>) -> Vec<Space> {
    spaces
        .read()
        .map(|spaces| {
            spaces
                .iter()
                .filter(|space| space.git_detected)
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// Roots affected by one fs event. Path normalization differences (macOS
/// `/var` ↔ `/private/var`) make exact prefixes unreliable, so an event
/// that matches no root arms every root — a cheap recompute that only emits
/// when the checksum or the head identity actually moved.
fn roots_for_event(roots: &HashMap<PathBuf, Watched>, event: &notify::Event) -> Vec<PathBuf> {
    let touched: Vec<PathBuf> = roots
        .keys()
        .filter(|root| {
            event
                .paths
                .iter()
                .any(|path| path == *root || path.starts_with(root))
        })
        .cloned()
        .collect();
    if touched.is_empty() {
        roots.keys().cloned().collect()
    } else {
        touched
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Debounce, FrameKey, GONE_CONFIRM, Recompute, Watched, fold_recompute, fold_snapshot,
    };
    use holt_proto::{CheckoutDiff, DiffFileSummary};
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    fn frame(branch: Option<&str>) -> CheckoutDiff {
        serde_json::from_value(serde_json::json!({
            "checkoutId": "checkout",
            "deviceId": "device",
            "cwd": "/repo",
            "patch": "",
            "files": [],
            "additions": 0,
            "deletions": 0,
            "truncated": false,
            "branch": branch,
            "headSha": "sha-1",
            "checksum": "sum",
            "updatedAt": "2026-12-04T00:00:00Z"
        }))
        .unwrap()
    }

    /// The same capture with one more file and one more added line — what a
    /// file added past the patch cap looks like: the checksum (of the capped
    /// patch) holds still, the summaries move.
    fn with_an_added_file(diff: &CheckoutDiff) -> CheckoutDiff {
        let mut moved = diff.clone();
        moved.files.push(DiffFileSummary {
            path: "zzz.txt".into(),
            old_path: None,
            status: "added".into(),
            additions: 1,
            deletions: 0,
            binary: false,
        });
        moved.additions += 1;
        moved
    }

    /// The same capture with its summaries moved but its checksum still —
    /// a file added past the patch cap, or the cap starting to bite.
    #[test]
    fn frame_key_moves_on_the_summaries_without_a_new_checksum() {
        let clean = frame(Some("main"));
        let mut one_file = clean.clone();
        one_file.files.push(DiffFileSummary {
            path: "aaa.txt".into(),
            old_path: None,
            status: "added".into(),
            additions: 45_000,
            deletions: 0,
            binary: false,
        });
        one_file.additions = 45_000;
        let two_files = with_an_added_file(&one_file);
        assert_eq!(
            two_files.checksum, one_file.checksum,
            "the capped patch is the same"
        );
        assert_ne!(FrameKey::of(&two_files), FrameKey::of(&one_file));

        let mut capped = one_file.clone();
        capped.truncated = true;
        assert_ne!(FrameKey::of(&capped), FrameKey::of(&one_file));

        let mut relabelled = two_files.clone();
        relabelled.files[0].path = "renamed.txt".into();
        assert_ne!(FrameKey::of(&relabelled), FrameKey::of(&two_files));
    }

    /// A checkout the stream carries: its last frame is on record, and an
    /// fs watcher covers it, so nothing but its own change re-reads it.
    fn carried() -> Watched {
        Watched {
            root: PathBuf::from("/repo"),
            debounce: Debounce::new(),
            poll_due: None,
            watching: true,
            last_frame: Some(FrameKey::of(&frame(Some("main")))),
            confirm_due: None,
        }
    }

    /// A same-commit switch moves the key on identity alone — the checksum
    /// holds still — while an unchanged re-capture is the same key whatever
    /// its `updated_at` says.
    #[test]
    fn frame_key_moves_on_head_identity_without_a_new_checksum() {
        let on_main = frame(Some("main"));
        assert_eq!(FrameKey::of(&on_main), FrameKey::of(&on_main));

        let on_topic = frame(Some("topic"));
        assert_eq!(
            on_topic.checksum, on_main.checksum,
            "the patch and HEAD are the same"
        );
        assert_ne!(FrameKey::of(&on_topic), FrameKey::of(&on_main));

        let detached = frame(None);
        assert_ne!(FrameKey::of(&detached), FrameKey::of(&on_main));
        assert_ne!(FrameKey::of(&detached), FrameKey::of(&on_topic));

        let mut restamped = on_main.clone();
        restamped.updated_at += chrono::Duration::seconds(30);
        assert_eq!(FrameKey::of(&restamped), FrameKey::of(&on_main));

        let mut moved = on_main;
        moved.head_sha = Some("sha-2".into());
        moved.checksum = "sum-2".into();
        assert_ne!(FrameKey::of(&moved), FrameKey::of(&restamped));
    }

    /// One failed read retires nothing — a repository can be mid-operation
    /// for a single capture. The second failure, by the deadline the first
    /// set, retires the checkout; past that, failures say nothing more.
    #[test]
    fn a_carried_checkout_is_retired_only_by_a_second_failed_read() {
        let start = Instant::now();
        let mut entry = carried();
        assert_eq!(fold_recompute(&mut entry, None, start), Recompute::Recheck);
        assert!(
            entry.last_frame.is_some() && entry.confirm_due.is_some(),
            "the first failure only schedules the deciding read"
        );
        // A failure before the deadline just pushes the deadline out.
        assert_eq!(
            fold_recompute(&mut entry, None, start + GONE_CONFIRM / 2),
            Recompute::Recheck
        );
        assert!(entry.last_frame.is_some(), "its last frame still stands");
        assert_eq!(
            fold_recompute(&mut entry, None, start + 2 * GONE_CONFIRM),
            Recompute::Retire
        );
        assert!(
            entry.last_frame.is_none(),
            "retired: the stream no longer carries it"
        );
        assert!(
            entry.confirm_due.is_some(),
            "a re-check is queued, so a checkout that comes back is picked up"
        );
        assert_eq!(
            fold_recompute(&mut entry, None, start + Duration::from_secs(60)),
            Recompute::Unchanged
        );
        assert!(entry.confirm_due.is_none(), "no further re-checks");
    }

    /// Readable again before the deadline: the last frame stands (an
    /// unchanged capture sends nothing), and whatever moved meanwhile goes
    /// out as one frame.
    #[test]
    fn a_recovery_before_the_deadline_keeps_the_last_frame_standing() {
        let start = Instant::now();
        let mut entry = carried();
        assert_eq!(fold_recompute(&mut entry, None, start), Recompute::Recheck);
        assert_eq!(
            fold_recompute(
                &mut entry,
                Some(&frame(Some("main"))),
                start + Duration::from_millis(100)
            ),
            Recompute::Unchanged
        );
        assert!(
            entry.confirm_due.is_none() && entry.last_frame.is_some(),
            "the re-check is off, the frame stands"
        );
        assert_eq!(
            fold_recompute(
                &mut entry,
                Some(&frame(Some("topic"))),
                start + Duration::from_millis(200)
            ),
            Recompute::Emit
        );
    }

    /// A checkout the stream never carried — unreadable since the seed —
    /// has nothing to retire: only a successful capture announces it.
    #[test]
    fn an_uncarried_checkout_is_only_announced_by_a_success() {
        let start = Instant::now();
        let mut entry = carried();
        entry.last_frame = None;
        assert_eq!(
            fold_recompute(&mut entry, None, start),
            Recompute::Unchanged
        );
        assert!(entry.confirm_due.is_none(), "nothing to decide");
        assert_eq!(
            fold_recompute(&mut entry, Some(&frame(None)), start),
            Recompute::Emit
        );
        assert!(entry.last_frame.is_some());
    }

    /// Retired, then back (a directory swapped out and in): it returns as a
    /// frame like any checkout the stream did not carry.
    #[test]
    fn a_retired_checkout_comes_back_as_a_frame() {
        let start = Instant::now();
        let mut entry = carried();
        assert_eq!(fold_recompute(&mut entry, None, start), Recompute::Recheck);
        assert_eq!(
            fold_recompute(&mut entry, None, start + GONE_CONFIRM),
            Recompute::Retire
        );
        assert_eq!(
            fold_recompute(
                &mut entry,
                Some(&frame(Some("main"))),
                start + 2 * GONE_CONFIRM
            ),
            Recompute::Emit
        );
        assert!(entry.last_frame.is_some() && entry.confirm_due.is_none());
    }

    /// The replace-all list publishes a capture the checkout's own path has
    /// not read yet — its change is still inside the debounce. That capture
    /// must become what the entry last sent, or the checkout reverting
    /// before its next read compares equal to a frame the UI never got.
    #[test]
    fn a_snapshot_read_becomes_the_last_frame_so_a_revert_still_frames() {
        let start = Instant::now();
        let clean = frame(Some("main"));
        let mut entry = carried();
        let published = with_an_added_file(&clean);
        assert_ne!(
            FrameKey::of(&published),
            entry.last_frame.clone().expect("carried"),
            "the disk moved since the entry's own last read"
        );

        fold_snapshot(&mut entry, &published);
        assert_eq!(
            fold_recompute(&mut entry, Some(&published), start),
            Recompute::Unchanged,
            "its own read of the published state sends nothing twice"
        );
        assert_eq!(
            fold_recompute(&mut entry, Some(&clean), start),
            Recompute::Emit,
            "the revert is a frame: the UI was last told the other state"
        );
    }

    #[test]
    fn debounce_fires_only_after_the_quiet_period() {
        let start = Instant::now();
        let mut debounce = Debounce::new();
        debounce.event(start);
        // Immediately after the event: still quiet.
        assert!(!debounce.tick(start + Duration::from_millis(50)));
        // Inside the quiet window a fresh event re-arms the deadline.
        debounce.event(start + Duration::from_millis(100));
        assert!(!debounce.tick(start + Duration::from_millis(250)));
        // Past the re-armed deadline it fires exactly once.
        assert!(debounce.tick(start + Duration::from_millis(400)));
        assert!(!debounce.tick(start + Duration::from_millis(500)));
    }

    #[test]
    fn debounce_without_events_never_fires() {
        let start = Instant::now();
        let mut debounce = Debounce::new();
        assert!(!debounce.tick(start + Duration::from_secs(10)));
    }
}
