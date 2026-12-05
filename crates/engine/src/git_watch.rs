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
//!
//! Every list frame — a subscriber's opening list as much as the list that
//! withdraws a retired checkout — is read by the watch loop and folded into
//! the bookkeeping that gates the frames after it. A checkout a list carried
//! is therefore one the watch carries, and its leaving is always announced.
//! Read by the subscriber itself, the opening list raced that bookkeeping: a
//! root moved away right after the list was taken was never recorded as
//! carried, and its last frame stood for good.
//!
//! The deciding read of a retirement cannot wait for an fs event. A watcher
//! whose own root goes away can die without a word: on Windows the pending
//! read completes with an error notify never forwards, and the read it
//! re-arms fails on the dead handle — no event reaches the loop, and the
//! root is covered, so it does not poll either. Every root's presence is
//! therefore probed at the poll cadence — by the identity of the directory
//! standing there, since another checkout can take the path between two
//! probes. A root that left, or was replaced, is re-read at once and loses
//! the coverage the map recorded (it polls until a sync batch re-attaches
//! it, which tears the dead watch down first); a root that returns is re-read
//! and re-attached. An attach takes its watch on one directory — the one
//! standing there before and after the call — because a watch taken while
//! another takes the path can come back taken and dead, reporting nothing
//! under the path, with the newcomer's identity on record where no probe
//! can tell: such a watch is torn down and taken again ([`take_watch`]).

use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, UNIX_EPOCH},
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

/// Poll cadence: a root without a working fs watcher is re-read this often,
/// and every root's presence is probed this often — the probe is one stat,
/// so it costs nothing beside a capture. It bounds how long a dead watcher's
/// checkout can keep its last frame standing.
const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// How long a checkout that failed one capture waits for the read that
/// decides whether it is really gone.
const GONE_CONFIRM: Duration = Duration::from_millis(600);

/// How many times one attach takes a root's watch before it leaves the root
/// to the polling fallback: the directory at the path has to stand still
/// across the call ([`take_watch`]).
const ATTACH_ATTEMPTS: u32 = 3;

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
    /// Subscribers waiting for their opening lists; the loop answers them
    /// all with one read (see [`WatchHub::opening`]).
    openings: VecDeque<tokio::sync::oneshot::Sender<Opening>>,
}

/// What a subscriber opens on: the list of every watched checkout, and the
/// frame receiver subscribed the moment the loop finished reading it — no
/// frame older than the list can follow it.
struct Opening {
    list: Vec<CheckoutDiff>,
    frames: broadcast::Receiver<serde_json::Value>,
}

/// Shared hub behind `WatchCheckoutDiffs`. Cloned into every subscriber
/// stream; the watch task runs while any subscriber lives.
pub(crate) struct WatchHub {
    git: Git,
    device_id: String,
    spaces: Arc<std::sync::RwLock<Vec<Space>>>,
    spaces_tx: tokio::sync::watch::Receiver<serde_json::Value>,
    state: Mutex<WatchState>,
    /// Wakes the loop for a queued opening list.
    opening_notify: tokio::sync::Notify,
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

/// The identity of the directory standing at a watched root — more than the
/// fact that one stands. Between two probes a checkout can leave and another
/// take its path, and a probe asking only "is there a directory here" would
/// call that steady while the watch on the path still belonged to the one
/// that left.
///
/// The birth time comes first: a directory deleted and another created at
/// the same path can even be handed the same inode back. Unix adds the
/// device and inode. Windows, where std's stable metadata carries no file
/// id, is left with the birth time alone: it travels with a directory and
/// no change under the root rewrites it — with a hole this cannot close: if
/// NTFS's tunneling hands a directory re-created under a name its
/// predecessor just left the predecessor's birth time, a swap that
/// completes between two probes reads as the same directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RootId {
    /// Birth time in nanoseconds since the epoch; 0 where the filesystem
    /// keeps none.
    created: u64,
    device: u64,
    inode: u64,
}

/// A root's identity off its metadata.
fn root_id(metadata: &std::fs::Metadata) -> RootId {
    let created = metadata
        .created()
        .ok()
        .and_then(|created| created.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |since| since.as_nanos() as u64);
    #[cfg(unix)]
    let (device, inode) = {
        use std::os::unix::fs::MetadataExt;
        (metadata.dev(), metadata.ino())
    };
    #[cfg(windows)]
    let (device, inode) = (0, 0);
    RootId {
        created,
        device,
        inode,
    }
}

/// What the last probe — or the last attach — found standing at a watched
/// root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RootPresence {
    /// Nothing has looked yet: there is no answer to compare against.
    Unprobed,
    Absent,
    /// A directory, by identity.
    There(RootId),
}

/// What stands at a path right now. Blocking — the attach batch calls it on
/// the blocking pool, beside the `watch` it belongs to; the loop's probes
/// go through `tokio::fs` for the same answer.
fn standing_at(root: &Path) -> RootPresence {
    std::fs::metadata(root)
        .ok()
        .filter(|metadata| metadata.is_dir())
        .map(|metadata| RootPresence::There(root_id(&metadata)))
        .unwrap_or(RootPresence::Absent)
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
    /// The watcher may still hold a watch on this root's path: it left
    /// while covered (see [`fold_presence`]). Windows keeps the dead handle
    /// in its map and macOS the path in its stream — and appending the path
    /// again does not replace it — so the next attach tears the old watch
    /// down first instead of stacking a second on the path.
    stale: bool,
    /// What stood at the root the last time anything looked — the directory
    /// the watch was attached to, and what every later probe is compared
    /// against. A covered root is not thereby a watched one: its watcher can
    /// die without a word when the root itself goes away, so the map's idea
    /// of coverage is checked against the filesystem, not trusted.
    standing: RootPresence,
    /// Next presence probe. `None` while one is in flight — a stat on a
    /// hung mount never returns, and that root is simply not probed again
    /// until it does.
    probe_due: Option<Instant>,
    /// Key of the last emitted frame — frames fire only when it changes,
    /// and `None` means the stream does not carry this checkout.
    last_frame: Option<FrameKey>,
    /// Set when a carried checkout's capture failed: the deadline of the
    /// deciding second read (see [`fold_recompute`]).
    confirm_due: Option<Instant>,
}

impl Watched {
    /// A checkout as the map first hears of it: covered by nothing, so on
    /// the polling fallback from now, and carried by nothing.
    fn new(root: PathBuf, now: Instant) -> Self {
        Self {
            root,
            debounce: Debounce::new(),
            poll_due: Some(now + POLL_INTERVAL),
            watching: false,
            stale: false,
            standing: RootPresence::Unprobed,
            probe_due: Some(now + POLL_INTERVAL),
            last_frame: None,
            confirm_due: None,
        }
    }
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

/// What a capture taken for a list frame concluded against the checkout's
/// last frame.
#[derive(Debug, PartialEq, Eq)]
enum Snapshot {
    /// The frame the stream last carried: the list shows it again, and
    /// nothing goes out.
    Same,
    /// Moved from the last frame — or there was none to move from, as with
    /// a checkout the map just gained. The recompute path would read the
    /// same state and find nothing to send, so the subscribers already on
    /// the stream learn of it from the list's read or never.
    Moved,
}

/// Fold a capture a list frame is about to publish into the checkout's
/// bookkeeping. The list makes it the checkout's last frame, whatever the
/// checkout's own recompute path last sent: its disk state may have moved
/// since, with the event still inside its debounce. Returns whether the
/// capture moved against that last frame. Pure.
fn fold_snapshot(entry: &mut Watched, diff: &CheckoutDiff) -> Snapshot {
    let key = FrameKey::of(diff);
    let moved = entry.last_frame.as_ref() != Some(&key);
    entry.last_frame = Some(key);
    entry.confirm_due = None;
    if moved {
        Snapshot::Moved
    } else {
        Snapshot::Same
    }
}

/// An opening read that could not capture the checkout. One failed capture
/// retires nothing, and this one must not retire it by the back door either:
/// the frame the stream carries stays, and the deciding read is queued.
/// Cleared here, the recompute path would find nothing left to retire, and
/// the subscribers already on the stream would keep the frame of a checkout
/// that left for good; confirmed by the second read, the retirement is the
/// replace-all list that path publishes to everyone. Pure.
fn fold_opening_failure(entry: &mut Watched, now: Instant) {
    entry.confirm_due = Some(now + GONE_CONFIRM);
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

/// What makes one checkout's capture due on a tick. The presence probe is
/// the one trigger that needs neither an fs event nor a polling fallback: a
/// covered root whose watcher died silently is due through it alone, and
/// through nothing else.
fn capture_due(
    entry: &mut Watched,
    recompute_all: bool,
    presence_moved: bool,
    now: Instant,
) -> bool {
    recompute_all
        || presence_moved
        || entry.debounce.tick(now)
        || entry.poll_due.is_some_and(|due| now >= due)
        || entry.confirm_due.is_some_and(|due| now >= due)
}

/// What one presence probe concluded about a checkout's root.
#[derive(Debug, PartialEq, Eq)]
enum Presence {
    /// The root is what it was last time: nothing follows.
    Steady,
    /// The root arrived, left, or was replaced since the last probe. The
    /// checkout is re-read at once.
    Moved,
}

/// Fold a presence probe's answer. Pure — time is injected. A root that
/// repeats its last answer moves nothing, and the first sight of a standing
/// root is no move: nothing was attached to another. A root that left, or
/// that another directory replaced while it was covered, loses the coverage
/// the map recorded: the watcher on it may be dead without having said so,
/// or attached to the directory that left, so from here the root is read by
/// the polling fallback, and the stale watch on its path is marked for the
/// next attach to tear down. The probe retires nothing by itself — the two
/// failed reads do ([`fold_recompute`]) — and a root that returns is only
/// re-read; its coverage comes back by a sync batch.
fn fold_presence(entry: &mut Watched, standing: RootPresence, now: Instant) -> Presence {
    let previous = std::mem::replace(&mut entry.standing, standing);
    match (previous, standing) {
        (RootPresence::Unprobed, RootPresence::There(_)) => Presence::Steady,
        (previous, standing) if previous == standing => Presence::Steady,
        _ => {
            if standing == RootPresence::Absent || entry.watching {
                entry.stale |= entry.watching;
                entry.watching = false;
                entry.poll_due = Some(now + POLL_INTERVAL);
            }
            Presence::Moved
        }
    }
}

/// The attach work one sync batch performs, planned on the loop and executed
/// off-thread: drop these roots, attach those.
#[derive(Clone)]
struct SyncBatch {
    removed: Vec<PathBuf>,
    fresh: Vec<PathBuf>,
    /// Roots in `fresh` whose path may still carry a watch: unwatched
    /// before they are watched again.
    reattach: Vec<PathBuf>,
}

/// What one sync batch concluded about a root: whether the fs watcher took
/// it, and which directory stood there as it did — the one that stood there
/// before and after the watch was taken, the baseline every later probe of
/// that root is compared against.
#[derive(Clone, Copy)]
struct Attach {
    watching: bool,
    standing: RootPresence,
}

/// One root's attach behind the three calls it makes: the shared watcher in
/// [`spawn_sync`], a scripted one in the tests.
trait WatchTake {
    /// What stands at the root now.
    fn standing(&mut self) -> RootPresence;
    /// Take the watch; whether the watcher took it.
    fn watch(&mut self) -> bool;
    /// Give the watch back.
    fn unwatch(&mut self);
}

/// Take a root's watch on one directory
/// (ADR-checkout-diff-watch-takes-its-watch-on-one-directory): the one
/// standing there before and after the call. A watch taken while another
/// directory is taking the path can come back taken and dead — on macOS it
/// then reports nothing under the path — and the identity read after the
/// call already names the newcomer, so no later probe can tell. Such a
/// watch is torn down and taken again; a path that still changes on the
/// last attempt is left with no watch, and the root polls.
fn take_watch(take: &mut impl WatchTake) -> Attach {
    for attempt in 1..=ATTACH_ATTEMPTS {
        let before = take.standing();
        let watching = take.watch();
        let standing = take.standing();
        if !watching || before == standing {
            return Attach { watching, standing };
        }
        take.unwatch();
        if attempt == ATTACH_ATTEMPTS {
            return Attach {
                watching: false,
                standing,
            };
        }
    }
    unreachable!("every attempt returns")
}

impl WatchTake for (&mut notify::RecommendedWatcher, &Path) {
    fn standing(&mut self) -> RootPresence {
        standing_at(self.1)
    }

    fn watch(&mut self) -> bool {
        self.0
            .watch(self.1, notify::RecursiveMode::Recursive)
            .is_ok()
    }

    fn unwatch(&mut self) {
        let _ = self.0.unwatch(self.1);
    }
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
                openings: VecDeque::new(),
            }),
            opening_notify: tokio::sync::Notify::new(),
        }
    }

    /// The `WatchCheckoutDiffs` reply: first a full list of every watched
    /// checkout, then one frame per change. The list is the loop's own read,
    /// folded into the bookkeeping that gates every later frame — one set of
    /// captures serves both, so a checkout the list carried is one the watch
    /// carries, and its leaving is announced. The frames are subscribed when
    /// the list is read, so none older than it follows it. What that read
    /// finds moved since the stream's last frames goes out to the
    /// subscribers already live as well ([`WatchHub::opening`]).
    pub(crate) fn subscribe(self: &Arc<Self>) -> holt_rpc::RpcReply {
        let (opening_tx, opening_rx) = tokio::sync::oneshot::channel();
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
            state.openings.push_back(opening_tx);
        }
        self.opening_notify.notify_one();
        // The guard dies with the stream. The receiver rides the unfold
        // state (it is not cloneable here), so each poll reuses the same
        // subscription.
        let stream = futures::stream::unfold(
            StreamState::Opening(SubscriberGuard { hub: self.clone() }, opening_rx),
            |state| async move {
                let (guard, mut frames) = match state {
                    StreamState::Opening(guard, opening) => match opening.await {
                        Ok(Opening { list, frames }) => {
                            // Opening list (list frame; the UI folds a full
                            // list as a replace-all).
                            let value = serde_json::to_value(&list).ok()?;
                            return Some((value, StreamState::Live(guard, frames)));
                        }
                        // The loop ended before it answered: nothing to stream.
                        Err(_) => return None,
                    },
                    StreamState::Live(guard, frames) => (guard, frames),
                };
                loop {
                    match frames.recv().await {
                        Ok(value) => {
                            return Some((value, StreamState::Live(guard, frames)));
                        }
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

    /// The list a subscriber opens on: a fresh capture of every checkout,
    /// folded into the bookkeeping exactly as [`WatchHub::resnapshot`] folds
    /// its list. Read by the subscriber itself, the list and that
    /// bookkeeping were two reads of one disk: a root that left between them
    /// was in the list and carried by nothing, so no later failed read ever
    /// announced it, and the frame it carried stood for good.
    ///
    /// What the read finds moved is delivered to the subscribers already on
    /// the stream as well. The list makes it the checkout's last frame, so
    /// the recompute path would find nothing to send when its own debounce
    /// read came — left to the list alone, the subscriber that opened last
    /// would see the change and the others never would. A capture that fails
    /// queues the deciding read and leaves the frame it carries
    /// ([`fold_opening_failure`]): the retirement, when it comes, is that
    /// path's replace-all list, which reaches everyone.
    async fn opening(
        &self,
        watched: &mut HashMap<PathBuf, Watched>,
        frames: &broadcast::Sender<serde_json::Value>,
        now: Instant,
    ) -> Vec<CheckoutDiff> {
        // A space the map has not gained yet (its sync batch is still due)
        // is watched from this list on.
        for space in git_spaces(&self.spaces) {
            let root = PathBuf::from(&space.path);
            if !watched.contains_key(&root) {
                watched.insert(root.clone(), Watched::new(root, now));
            }
        }
        let mut out = Vec::new();
        for entry in watched.values_mut() {
            match self
                .git
                .working_tree(&entry.root.display().to_string(), &self.device_id)
                .await
            {
                Ok(diff) => {
                    if fold_snapshot(entry, &diff) == Snapshot::Moved
                        && let Ok(value) = serde_json::to_value(&diff)
                    {
                        // No subscriber besides the one opening means Err
                        // — nothing to do: its list carries the capture.
                        let _ = frames.send(value);
                    }
                    out.push(diff);
                }
                Err(_) => fold_opening_failure(entry, now),
            }
        }
        out
    }

    /// Re-read one checkout for a replace-all list and fold what it
    /// answered. A capture becomes its last frame; a failure carries it no
    /// longer — the list it is left out of goes to every subscriber — and
    /// queues the re-check that brings the checkout back if it returns.
    async fn recapture(&self, entry: &mut Watched, now: Instant) -> Option<CheckoutDiff> {
        match self
            .git
            .working_tree(&entry.root.display().to_string(), &self.device_id)
            .await
        {
            Ok(diff) => {
                fold_snapshot(entry, &diff);
                Some(diff)
            }
            Err(_) => {
                entry.last_frame = None;
                entry.confirm_due = Some(now + GONE_CONFIRM);
                None
            }
        }
    }

    /// The replace-all list that withdraws a retired checkout: a fresh
    /// capture of every checkout the map still carries. One that cannot be
    /// read right now leaves the map too, with a re-check queued — the list
    /// the consumers fold and the map's own idea of who is live must agree,
    /// or a checkout dropped by accident could never come back as a frame.
    async fn resnapshot(
        &self,
        watched: &mut HashMap<PathBuf, Watched>,
        now: Instant,
    ) -> Vec<CheckoutDiff> {
        let mut out = Vec::new();
        for entry in watched.values_mut() {
            if entry.last_frame.is_none() {
                continue;
            }
            if let Some(diff) = self.recapture(entry, now).await {
                out.push(diff);
            }
        }
        out
    }

    /// The watch loop: own the notify watcher, answer opening lists,
    /// debounce events, probe each root's presence, poll uncovered roots,
    /// follow space changes, emit frames gated on the checksum and the head
    /// identity, and retire a checkout that stops being readable.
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
                (root.clone(), Watched::new(root, now))
            })
            .collect();

        let mut ticker = tokio::time::interval(Duration::from_millis(100));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // One attach batch at a time; `sync_needed` requests the next one.
        let mut sync_needed = true;
        let mut syncing: Option<(SyncBatch, tokio::task::JoinHandle<HashMap<PathBuf, Attach>>)> =
            None;
        // Set when a sync batch lands: one recompute pass heals anything the
        // pre-attach polls could not have seen.
        let mut catch_up = false;
        // Presence probes in flight, by root. Never awaited on the loop: a
        // stat on a hung mount would stall every checkout's frames behind
        // it. Each is harvested on a later tick; until it answers, its root
        // is not probed again — one blocked thread per hung root, not one
        // per cadence.
        let mut probing: HashMap<PathBuf, tokio::task::JoinHandle<RootPresence>> = HashMap::new();
        loop {
            if cancel.is_cancelled() {
                break;
            }
            // Opening lists go out before anything else: a subscriber waits
            // on its list for its first frame. One read answers every
            // request queued so far; the receivers are subscribed the moment
            // it is done, with no await between, so every frame a subscriber
            // then receives is at least as new as its list. A capture the
            // read finds moved goes to the subscribers already live during
            // the read — before these receivers exist, so none of them gets
            // it twice.
            let openings: Vec<_> = {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                std::mem::take(&mut state.openings).into_iter().collect()
            };
            if !openings.is_empty() {
                let list = self.opening(&mut watched, &frames, Instant::now()).await;
                for opening in openings {
                    let _ = opening.send(Opening {
                        list: list.clone(),
                        frames: frames.subscribe(),
                    });
                }
            }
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
                // A subscriber queued an opening list: served at the top of
                // the loop.
                _ = self.opening_notify.notified() => {}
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
                    // The probes that answered: each re-arms its root, and a
                    // root that moved makes its capture due and asks for a
                    // sync — to drop what is left of its old watch, or to
                    // attach a live one now that the root is back.
                    let mut moved: Vec<PathBuf> = Vec::new();
                    for (root, job) in std::mem::take(&mut probing).drain() {
                        if !job.is_finished() {
                            probing.insert(root, job);
                            continue;
                        }
                        let Some(entry) = watched.get_mut(&root) else {
                            continue;
                        };
                        match job.await {
                            Ok(standing) => {
                                entry.probe_due = Some(now + POLL_INTERVAL);
                                if fold_presence(entry, standing, now) == Presence::Moved {
                                    moved.push(root);
                                }
                            }
                            // A probe that answered nothing (it was aborted
                            // or panicked) decides nothing: the root keeps
                            // its last answer, and is probed again on the
                            // cadence — never on the next tick.
                            Err(_) => entry.probe_due = Some(now + POLL_INTERVAL),
                        }
                    }
                    if !moved.is_empty() {
                        sync_needed = true;
                    }
                    let recompute_all = std::mem::take(&mut catch_up);
                    let mut retired = false;
                    for entry in watched.values_mut() {
                        if entry.probe_due.is_some_and(|due| now >= due) {
                            // In flight from here: `probe_due` is what says
                            // so, so the root is not probed twice.
                            entry.probe_due = None;
                            let root = entry.root.clone();
                            probing.insert(root.clone(), tokio::spawn(async move {
                                match tokio::fs::metadata(&root).await {
                                    Ok(metadata) if metadata.is_dir() => {
                                        RootPresence::There(root_id(&metadata))
                                    }
                                    _ => RootPresence::Absent,
                                }
                            }));
                        }
                        let due = capture_due(
                            entry,
                            recompute_all,
                            moved.contains(&entry.root),
                            now,
                        );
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
                        let list = self.resnapshot(&mut watched, now).await;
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

/// Where one subscriber's stream is: waiting for its opening list, or
/// receiving frames.
enum StreamState {
    Opening(SubscriberGuard, tokio::sync::oneshot::Receiver<Opening>),
    Live(SubscriberGuard, broadcast::Receiver<serde_json::Value>),
}

/// Plan one attach batch against the current git-detected spaces: roots the
/// map lost, and map entries (existing or not yet present) the fs watcher
/// does not cover yet — among those, the ones whose path may still carry a
/// watch. Pure map/spaces reading — safe on the loop.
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
    let reattach = fresh
        .iter()
        .filter(|root| watched.get(*root).is_some_and(|entry| entry.stale))
        .cloned()
        .collect();
    SyncBatch {
        removed,
        fresh,
        reattach,
    }
}

/// Run one attach batch entirely off the runtime's thread: the shared
/// watcher is taken out of the guard, its `unwatch`/`watch` calls (each a
/// potential blocking handshake on macOS) run on the blocking pool, and the
/// watcher is put back. Each fresh root's watch is taken by [`take_watch`],
/// on one directory. Returns what the batch concluded per fresh root —
/// empty when the watcher is gone entirely, which leaves every root polling.
fn spawn_sync(
    watcher: Arc<tokio::sync::Mutex<Option<notify::RecommendedWatcher>>>,
    batch: SyncBatch,
) -> tokio::task::JoinHandle<HashMap<PathBuf, Attach>> {
    tokio::spawn(async move {
        let mut guard = watcher.lock().await;
        let Some(current) = guard.take() else {
            return HashMap::new();
        };
        let job = tokio::task::spawn_blocking(move || {
            let mut current = current;
            for root in batch.removed.iter().chain(batch.reattach.iter()) {
                let _ = current.unwatch(root);
            }
            let outcomes = batch
                .fresh
                .iter()
                .map(|root| {
                    // Looked at beside the attach, on the same thread: the
                    // watch belongs to the directory standing there now —
                    // and it is taken again until one directory stands there
                    // across the whole call.
                    (
                        root.clone(),
                        take_watch(&mut (&mut current, root.as_path())),
                    )
                })
                .collect::<HashMap<PathBuf, Attach>>();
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

/// Fold a finished batch's outcomes into the map: removed roots drop, fresh
/// roots gain (or lose) fs coverage and learn what stood there as they did
/// — the baseline their next probe is compared against. Whatever the batch
/// found on a root's path, it is now the one watch this batch attached —
/// live, or none: the stale one was torn down first.
fn apply_sync(
    watched: &mut HashMap<PathBuf, Watched>,
    batch: &SyncBatch,
    outcomes: &HashMap<PathBuf, Attach>,
) {
    for root in &batch.removed {
        watched.remove(root);
    }
    for root in &batch.fresh {
        // No outcome at all: the watcher is gone, so the root keeps polling
        // and its first probe says what stands there.
        let attach = outcomes.get(root).copied().unwrap_or(Attach {
            watching: false,
            standing: RootPresence::Unprobed,
        });
        let poll_due = (!attach.watching).then(|| Instant::now() + POLL_INTERVAL);
        match watched.get_mut(root) {
            Some(entry) => {
                entry.watching = attach.watching;
                entry.poll_due = poll_due;
                entry.stale = false;
                entry.standing = attach.standing;
            }
            None => {
                let mut entry = Watched::new(root.clone(), Instant::now());
                entry.watching = attach.watching;
                entry.poll_due = poll_due;
                entry.standing = attach.standing;
                watched.insert(root.clone(), entry);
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
        ATTACH_ATTEMPTS, Attach, Debounce, FrameKey, GONE_CONFIRM, POLL_INTERVAL, Presence,
        Recompute, RootId, RootPresence, Snapshot, WatchTake, Watched, apply_sync, capture_due,
        fold_opening_failure, fold_presence, fold_recompute, fold_snapshot, plan_sync, root_id,
        standing_at, take_watch,
    };
    use holt_proto::{CheckoutDiff, DiffFileSummary, Space};
    use std::collections::{HashMap, VecDeque};
    use std::path::PathBuf;
    use std::sync::{Arc, RwLock};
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
            stale: false,
            standing: RootPresence::There(directory(7)),
            probe_due: Some(Instant::now() + POLL_INTERVAL),
            last_frame: Some(FrameKey::of(&frame(Some("main")))),
            confirm_due: None,
        }
    }

    /// A directory's identity, by a number standing for one.
    fn directory(id: u64) -> RootId {
        RootId {
            created: id,
            device: 1,
            inode: id,
        }
    }

    /// A git-detected space at `path`.
    fn space(path: &str) -> Space {
        Space {
            id: path.to_string(),
            device_id: "device".into(),
            path: path.into(),
            name: None,
            git_detected: true,
            git_checked_at: None,
            checkout_id: None,
            created_at: chrono::Utc::now(),
        }
    }

    /// Two directories are two identities, and one directory is the same
    /// identity every time it is read — what the probe compares, and what
    /// decides whether the watch on a path is attached again.
    #[test]
    fn two_directories_never_share_an_identity() {
        let first = tempfile::tempdir().unwrap();
        // Far enough apart that even a coarse filesystem clock records two
        // creation times.
        std::thread::sleep(Duration::from_millis(20));
        let second = tempfile::tempdir().unwrap();
        let read = |dir: &tempfile::TempDir| root_id(&std::fs::metadata(dir.path()).unwrap());
        let (a, b) = (read(&first), read(&second));
        assert_ne!(a, b, "two directories are two identities");
        assert_eq!(a, read(&first), "one directory reads the same every time");
        // A change under the root is no part of its identity.
        std::fs::write(first.path().join("file"), "x").unwrap();
        assert_eq!(a, read(&first), "a file written under it leaves it itself");

        assert_eq!(standing_at(first.path()), RootPresence::There(a));
        assert_eq!(
            standing_at(&first.path().join("file")),
            RootPresence::Absent,
            "a file is no root"
        );
        // And a path with nothing standing at it.
        let removed = second.path().to_path_buf();
        drop(second);
        assert_eq!(standing_at(&removed), RootPresence::Absent);
    }

    /// The hole the probe closes: a covered root whose watcher died
    /// silently raises no event and does not poll, so on a tick nothing
    /// about it is due — until the probe finds the root gone.
    #[test]
    fn a_covered_root_is_due_through_the_probe_alone() {
        let start = Instant::now();
        let mut entry = carried();
        assert!(
            !capture_due(&mut entry, false, false, start),
            "no event, no poll, no probe: nothing re-reads a dead watcher's root"
        );
        assert!(capture_due(&mut entry, false, true, start));
    }

    /// A probe that repeats the last answer moves nothing. One that finds
    /// the root gone drops the coverage the map recorded — the watcher on it
    /// cannot be trusted — and puts the root on the polling fallback; the
    /// probe itself retires nothing, the two failed reads do. A root that
    /// returns is only re-read: its coverage comes back by a sync batch.
    #[test]
    fn a_root_that_left_loses_the_coverage_the_map_believed() {
        let start = Instant::now();
        let mut entry = carried();
        assert_eq!(
            fold_presence(&mut entry, RootPresence::There(directory(7)), start),
            Presence::Steady
        );
        assert!(
            entry.watching && entry.poll_due.is_none(),
            "a steady probe changes nothing"
        );

        assert_eq!(
            fold_presence(&mut entry, RootPresence::Absent, start),
            Presence::Moved
        );
        assert!(
            !entry.watching,
            "the watcher on a root that left may be dead"
        );
        assert!(entry.stale, "its path may still carry that watch");
        assert_eq!(
            entry.poll_due,
            Some(start + POLL_INTERVAL),
            "the root polls until a sync re-attaches it"
        );
        assert!(
            entry.last_frame.is_some(),
            "the probe retires nothing by itself"
        );

        assert_eq!(
            fold_presence(&mut entry, RootPresence::Absent, start + POLL_INTERVAL),
            Presence::Steady
        );
        assert_eq!(
            fold_presence(
                &mut entry,
                RootPresence::There(directory(7)),
                start + 2 * POLL_INTERVAL
            ),
            Presence::Moved
        );
        assert!(
            !entry.watching && entry.poll_due.is_some() && entry.stale,
            "back, but not yet covered: a sync batch does that"
        );
    }

    /// Between two probes a checkout can leave and another take its path,
    /// and no probe ever sees the path empty. The identity is what tells the
    /// two apart: the second directory is a root that moved as far as the
    /// watch is concerned — re-read at once, its coverage dropped, the stale
    /// watch marked — though a directory stood there the whole time.
    #[test]
    fn a_replaced_root_is_a_root_that_moved() {
        let start = Instant::now();
        let mut entry = carried();
        assert_eq!(
            fold_presence(&mut entry, RootPresence::There(directory(8)), start),
            Presence::Moved
        );
        assert!(
            !entry.watching && entry.stale,
            "the watch on the path belonged to the directory that left"
        );
        assert_eq!(entry.standing, RootPresence::There(directory(8)));
        assert_eq!(
            fold_presence(
                &mut entry,
                RootPresence::There(directory(8)),
                start + POLL_INTERVAL
            ),
            Presence::Steady,
            "the new directory, seen again, is steady"
        );

        // Never covered: no watch to drop, and the root is re-read all the same.
        let mut uncovered = carried();
        uncovered.watching = false;
        uncovered.poll_due = Some(start);
        assert_eq!(
            fold_presence(&mut uncovered, RootPresence::There(directory(9)), start),
            Presence::Moved
        );
        assert!(!uncovered.stale && !uncovered.watching);

        // First sight of a standing root is no move: nothing was ever
        // attached to another.
        let mut fresh = carried();
        fresh.watching = false;
        fresh.poll_due = Some(start);
        fresh.standing = RootPresence::Unprobed;
        assert_eq!(
            fold_presence(&mut fresh, RootPresence::There(directory(1)), start),
            Presence::Steady
        );
        // A root found absent before anything else is a move: it is re-read,
        // and a sync is asked for.
        let mut missing = carried();
        missing.watching = false;
        missing.poll_due = Some(start);
        missing.standing = RootPresence::Unprobed;
        assert_eq!(
            fold_presence(&mut missing, RootPresence::Absent, start),
            Presence::Moved
        );
    }

    /// A root that was never covered has no watch to tear down, and the
    /// batch attaches it plainly. A root that left while covered has its
    /// stale watch unwatched first — appending the path again would not
    /// replace it — and once the batch lands the path carries exactly what
    /// it attached: a live watch, or none. An attach records the directory
    /// it was attached to: the baseline its next probe is compared against.
    #[test]
    fn a_sync_batch_tears_down_a_stale_watch_before_reattaching() {
        let start = Instant::now();
        let mut gone = carried();
        assert_eq!(
            fold_presence(&mut gone, RootPresence::Absent, start),
            Presence::Moved
        );
        let mut uncovered = carried();
        uncovered.root = PathBuf::from("/uncovered");
        uncovered.watching = false;
        uncovered.poll_due = Some(start);
        let mut watched = HashMap::new();
        watched.insert(PathBuf::from("/repo"), gone);
        watched.insert(PathBuf::from("/uncovered"), uncovered);
        let spaces = Arc::new(RwLock::new(vec![
            space("/repo"),
            space("/uncovered"),
            space("/fresh"),
            space("/covered"),
        ]));
        watched.insert(PathBuf::from("/covered"), carried());

        let batch = plan_sync(&watched, &spaces);
        assert!(batch.removed.is_empty());
        assert_eq!(
            batch.fresh,
            vec![
                PathBuf::from("/repo"),
                PathBuf::from("/uncovered"),
                PathBuf::from("/fresh")
            ]
        );
        assert_eq!(
            batch.reattach,
            vec![PathBuf::from("/repo")],
            "only the root whose path may still carry a watch"
        );

        // The attach refused the absent root and took the other two.
        let attached = |standing: RootPresence| Attach {
            watching: true,
            standing,
        };
        let outcomes = HashMap::from([
            (
                PathBuf::from("/uncovered"),
                attached(RootPresence::There(directory(3))),
            ),
            (
                PathBuf::from("/fresh"),
                attached(RootPresence::There(directory(4))),
            ),
        ]);
        apply_sync(&mut watched, &batch, &outcomes);
        let gone = &watched[&PathBuf::from("/repo")];
        assert!(
            !gone.watching && !gone.stale,
            "nothing is left on the path: the stale watch went with the batch"
        );
        assert!(gone.poll_due.is_some(), "and the root polls");
        assert!(watched[&PathBuf::from("/uncovered")].watching);
        let fresh = &watched[&PathBuf::from("/fresh")];
        assert!(fresh.watching && fresh.probe_due.is_some());
        assert_eq!(
            fresh.standing,
            RootPresence::There(directory(4)),
            "the attach says which directory the watch belongs to"
        );

        // The next pass has nothing left to attach.
        let batch = plan_sync(&watched, &spaces);
        assert_eq!(batch.fresh, vec![PathBuf::from("/repo")]);
        assert!(batch.reattach.is_empty());
    }

    /// A watcher scripted call by call: what stands at the root on each
    /// look, and whether each `watch` takes.
    struct Scripted {
        standings: VecDeque<RootPresence>,
        watching: VecDeque<bool>,
        watches: usize,
        unwatches: usize,
    }

    impl Scripted {
        fn new(
            standings: impl IntoIterator<Item = RootPresence>,
            watching: impl IntoIterator<Item = bool>,
        ) -> Self {
            Self {
                standings: standings.into_iter().collect(),
                watching: watching.into_iter().collect(),
                watches: 0,
                unwatches: 0,
            }
        }
    }

    impl WatchTake for Scripted {
        fn standing(&mut self) -> RootPresence {
            self.standings
                .pop_front()
                .expect("the script has a look left")
        }

        fn watch(&mut self) -> bool {
            self.watches += 1;
            self.watching
                .pop_front()
                .expect("the script has a watch left")
        }

        fn unwatch(&mut self) {
            self.unwatches += 1;
        }
    }

    /// The watch is taken on one directory. A directory that stands still
    /// across the call is watched once, and it is the baseline. Another
    /// taking the path while the watch is being taken gets that watch torn
    /// down and a second one on itself — the first may be dead, and nothing
    /// later can tell. A path that still changes on the last attempt is left
    /// with no watch at all: the root polls rather than trust a watch that
    /// may report nothing.
    #[test]
    fn a_watch_taken_across_a_swap_is_taken_again() {
        let left = RootPresence::There(directory(1));
        let newcomer = RootPresence::There(directory(2));

        let mut steady = Scripted::new([left, left], [true]);
        let attach = take_watch(&mut steady);
        assert!(attach.watching, "a watch on a still directory is taken");
        assert_eq!(attach.standing, left, "that directory is the baseline");
        assert_eq!((steady.watches, steady.unwatches), (1, 0));

        let mut swapped = Scripted::new([left, newcomer, newcomer, newcomer], [true, true]);
        let attach = take_watch(&mut swapped);
        assert!(attach.watching, "the watch is taken again, and taken");
        assert_eq!(
            attach.standing, newcomer,
            "on the directory that took the path"
        );
        assert_eq!(
            (swapped.watches, swapped.unwatches),
            (2, 1),
            "the first watch went back first"
        );

        // A watch the watcher refuses is the batch's answer as it stands.
        let mut refused = Scripted::new([left, newcomer], [false]);
        let attach = take_watch(&mut refused);
        assert!(!attach.watching);
        assert_eq!(
            (refused.watches, refused.unwatches),
            (1, 0),
            "nothing was taken, so nothing goes back"
        );

        let mut restless = Scripted::new(
            [left, newcomer, newcomer, left, left, newcomer],
            [true; ATTACH_ATTEMPTS as usize],
        );
        let attach = take_watch(&mut restless);
        assert!(
            !attach.watching,
            "a path that keeps changing is left unwatched"
        );
        assert_eq!(attach.standing, newcomer);
        assert_eq!(
            (restless.watches, restless.unwatches),
            (ATTACH_ATTEMPTS as usize, ATTACH_ATTEMPTS as usize),
            "every watch went back: nothing of the batch stays on the path"
        );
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

    /// An opening read that finds the checkout moved since the stream's last
    /// frame makes its capture that last frame — and then the recompute
    /// path sends nothing when its own debounce read comes. So the capture
    /// is owed to the subscribers already on the stream the moment the list
    /// is read: left to the list alone, the subscriber that opened last
    /// would see the change and the others never would.
    #[test]
    fn an_opening_read_that_finds_a_change_owes_it_to_every_subscriber() {
        let start = Instant::now();
        let clean = frame(Some("main"));
        let mut entry = carried();
        let moved = with_an_added_file(&clean);
        assert_eq!(
            fold_snapshot(&mut entry, &moved),
            Snapshot::Moved,
            "a capture the stream has not carried goes out to everyone"
        );
        assert_eq!(
            fold_recompute(&mut entry, Some(&moved), start),
            Recompute::Unchanged,
            "the recompute path would have sent nothing"
        );
        // A third subscriber opening on the same state moves nothing.
        assert_eq!(fold_snapshot(&mut entry, &moved), Snapshot::Same);

        // A checkout the map just gained has no last frame at all: its first
        // capture is a change for the subscribers already live, who have
        // never seen it.
        let mut fresh = Watched::new(PathBuf::from("/repo"), start);
        assert_eq!(fold_snapshot(&mut fresh, &clean), Snapshot::Moved);
        assert_eq!(fold_snapshot(&mut fresh, &clean), Snapshot::Same);
    }

    /// An opening read that cannot capture a carried checkout must not
    /// retire it by the back door. The frame the stream carries stays on
    /// record and the deciding read is queued: confirmed, the retirement is
    /// the replace-all list every subscriber folds; cleared by the failed
    /// read instead, nothing would ever be left to retire.
    #[test]
    fn an_opening_read_that_fails_leaves_the_retirement_to_the_deciding_read() {
        let start = Instant::now();
        let mut entry = carried();
        let last = entry.last_frame.clone();
        fold_opening_failure(&mut entry, start);
        assert_eq!(
            entry.last_frame, last,
            "the frame the stream carries is still on record"
        );
        assert_eq!(
            entry.confirm_due,
            Some(start + GONE_CONFIRM),
            "and the deciding read is queued"
        );
        // A good read before the deadline ends the matter.
        assert_eq!(
            fold_recompute(
                &mut entry,
                Some(&frame(Some("main"))),
                start + GONE_CONFIRM / 2
            ),
            Recompute::Unchanged
        );
        fold_opening_failure(&mut entry, start);
        assert_eq!(
            fold_recompute(&mut entry, None, start + GONE_CONFIRM),
            Recompute::Retire,
            "the second failure retires it, to everyone"
        );

        // A checkout nothing was carried for stays that way.
        let mut fresh = Watched::new(PathBuf::from("/repo"), start);
        fold_opening_failure(&mut fresh, start);
        assert!(fresh.last_frame.is_none());
        assert_eq!(
            fold_recompute(&mut fresh, None, start + GONE_CONFIRM),
            Recompute::Unchanged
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
