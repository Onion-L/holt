//! Live Turn change-set delivery (ADR-turn-change-sets-and-review, ticket 01): the
//! `WatchTurnChangeSet` subscription.
//!
//! One `notify` watcher per chat working directory — the working tree and
//! its `.git`, so staging and branch moves count too — with the git watch's
//! 200 ms quiet window; a root the watcher cannot cover degrades to 2 s
//! polling. A frame fires only when the change set actually moved, so the
//! UI's fold stays idempotent. The stream stays open across Turns — the
//! `final` phase is a frame, not the end — and ends when the UI drops it.
//!
//! The Turn terminal event drives the final frame, read by the event's
//! message id: an auto-advanced next Turn can begin before this task runs,
//! and the settled Turn's frozen result must survive that.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::channel::mpsc;
use holt_proto::{TurnChangeSet, TurnChangeSetPhase, TurnChangeSetReply, TurnFileChange};
use notify::Watcher as _;
use tokio::sync::broadcast;

use crate::git::Git;
use crate::git_watch::Debounce;
use crate::turn_changes::{PendingFinals, TurnChanges};
use crate::turn_events::TurnEvents;

/// Poll cadence for roots without a working fs watcher.
const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// What a frame changed by: two captures are the same frame when the phase,
/// files, message identity, and truncation agree.
type FrameKey = (String, TurnChangeSetPhase, Vec<TurnFileChange>, bool);

fn frame_key(change_set: &TurnChangeSet) -> FrameKey {
    (
        change_set.message_id.clone(),
        change_set.phase,
        change_set.files.clone(),
        change_set.truncated,
    )
}

/// A subscription over one chat: the current change set, then a fresh frame
/// each time it moves. The task ends when the receiver drops or the watcher
/// dies.
pub(crate) fn subscribe(
    root: PathBuf,
    chat_id: String,
    git: Git,
    device_id: String,
    changes: Arc<TurnChanges>,
    turn_events: TurnEvents,
) -> Result<mpsc::Receiver<serde_json::Value>, String> {
    let (mut out_tx, out_rx) = mpsc::channel::<serde_json::Value>(16);
    let mut events = turn_events.subscribe();
    let mut retractions = changes.subscribe_retractions();
    let mut attributions = changes.subscribe_attributions();
    tokio::spawn(async move {
        // While this task lives the queue driver may arm its final-frame
        // signal on the chat; the claim drops on every exit below.
        let _claim = changes.watcher_claim(&chat_id);
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<notify::Event>(256);
        // Creating and arming the watcher blocks: FSEventStream registration
        // (macOS) is a synchronous RPC to the system's fseventsd and, with
        // several engines in one process, has been observed to park for tens
        // of seconds. Two consequences, both load-bearing here: the arm runs
        // on the blocking pool — never on the runtime thread (a synchronous
        // stall there starves every other task) — and the loop below starts
        // IMMEDIATELY, polling until the arm lands, so frame delivery never
        // waits for fseventsd.
        let root_for_watch = root.clone();
        let (armed_tx, mut armed_rx) = tokio::sync::oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let armed = notify::recommended_watcher(move |result: Result<notify::Event, _>| {
                if let Ok(event) = result {
                    let _ = event_tx.blocking_send(event);
                }
            })
            .and_then(|mut watcher| {
                watcher
                    .watch(&root_for_watch, notify::RecursiveMode::Recursive)
                    .map(|()| watcher)
            });
            let _ = armed_tx.send(armed);
        });
        // A root that cannot be watched still streams — it polls instead of
        // failing the whole subscription. Until the arm lands (or if it
        // never does) the poll cadence below is the frame source.
        let mut watcher: Option<notify::RecommendedWatcher> = None;
        let mut arm_failed = false;
        let mut poll_due = Some(Instant::now() + POLL_INTERVAL);
        let mut debounce = Debounce::new();
        let mut pending_finals = PendingFinals::default();
        let mut last: Option<FrameKey> = None;
        let mut last_message: Option<String> = None;

        let mut ticker = tokio::time::interval(Duration::from_millis(100));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                event = event_rx.recv() => {
                    if event.is_none() {
                        break;
                    }
                    debounce.event(Instant::now());
                }
                armed = &mut armed_rx, if watcher.is_none() && !arm_failed => {
                    match armed {
                        Ok(Ok(armed_watcher)) => {
                            watcher = Some(armed_watcher);
                            // The fs stream takes over from polling — but
                            // events missed while the stream was arming must
                            // not be lost: nudge the debounce so the next
                            // quiet window recaptures the current tree (the
                            // frame key dedups if nothing moved).
                            poll_due = None;
                            debounce.event(Instant::now());
                        }
                        Ok(Err(error)) => {
                            arm_failed = true;
                            tracing::warn!(%error, root = %root.display(), "turn change watch unavailable");
                        }
                        Err(_) => {
                            // The arming task died without answering — same
                            // degrade-to-poll as a failed arm.
                            arm_failed = true;
                            tracing::warn!(root = %root.display(), "turn change watch arming task lost");
                        }
                    }
                }
                event = events.recv() => match event {
                    Ok(event) if event.chat_id == chat_id => {
                        // The settled Turn's final change set is already
                        // stored before the event is published; reading it
                        // by message id survives the next Turn's admission.
                        // Emit NOW, not on the ticker: the queue driver
                        // holds the next queued Turn on this emission, so
                        // the UI's card lands before the queued message's
                        // doc frames (user-visible order). The ticker's
                        // pending_finals pass stays as the backstop; its
                        // re-read dedups on the frame key.
                        if let Ok(Some(change_set)) = changes
                            .read_message(&git, &device_id, &chat_id, &event.message_id)
                            .await
                        {
                            let _ = emit(&mut out_tx, &mut last, change_set);
                        }
                        changes.fire_final_signal(&chat_id, &event.message_id);
                        pending_finals.push(event.message_id);
                        debounce.event(Instant::now());
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        debounce.event(Instant::now());
                    }
                    Err(broadcast::error::RecvError::Closed) => {}
                },
                retracted = retractions.recv() => match retracted {
                    Ok((chat, message_id)) if chat == chat_id => {
                        // The Turn was pruned by an edit: its card must drop
                        // even though the working tree kept the edits. An
                        // empty set is the retraction the UI retires cards
                        // on; `final` closes the id's recorded history.
                        if emit(&mut out_tx, &mut last, retraction(&chat_id, &message_id)).is_err() {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        // A missed retraction self-corrects when the id the
                        // stream last showed is gone from the registry.
                        if let Some(message_id) = last_message.clone()
                            && changes.snapshot_message(&chat_id, &message_id).is_none()
                            && emit(&mut out_tx, &mut last, retraction(&chat_id, &message_id)).is_err()
                        {
                            break;
                        }
                        debounce.event(Instant::now());
                    }
                    Err(broadcast::error::RecvError::Closed) => {}
                },
                attributed = attributions.recv() => match attributed {
                    Ok(chat) if chat == chat_id => {
                        debounce.event(Instant::now());
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        debounce.event(Instant::now());
                    }
                    Err(broadcast::error::RecvError::Closed) => {}
                },
                _ = ticker.tick() => {
                    // The subscription is gone even on a quiet tree — end
                    // the watch instead of ticking forever.
                    if out_tx.is_closed() {
                        break;
                    }
                    let now = Instant::now();
                    if let Some(message_id) = pending_finals.pop() {
                        // The final frame outranks the current Turn's live
                        // one for this tick.
                        if let Ok(Some(change_set)) = changes
                            .read_message(&git, &device_id, &chat_id, &message_id)
                            .await
                            && emit(&mut out_tx, &mut last, change_set).is_err()
                        {
                            break;
                        }
                        continue;
                    }
                    // A new Turn's identity is a change by itself, and the
                    // opening frame must not wait for filesystem activity.
                    let message = changes.current_message(&chat_id);
                    let turned = message != last_message;
                    let quiet = debounce.tick(now);
                    // `last` is None only before the opening frame: fire on
                    // the first tick so an already-settled Turn shows at once.
                    let due = last.is_none()
                        || turned
                        || quiet
                        || poll_due.is_some_and(|due| now >= due);
                    if !due {
                        continue;
                    }
                    last_message = message;
                    if poll_due.is_some() {
                        poll_due = Some(now + POLL_INTERVAL);
                    }
                    let Ok(Some(change_set)) = changes.read(&git, &device_id, &chat_id).await
                    else {
                        continue;
                    };
                    if emit(&mut out_tx, &mut last, change_set).is_err() {
                        break;
                    }
                }
            }
        }
    });
    Ok(out_rx)
}

/// Send `change_set` unless it repeats the last frame. `Err` means the
/// subscriber is gone, not a malformed value.
fn emit(
    out: &mut mpsc::Sender<serde_json::Value>,
    last: &mut Option<FrameKey>,
    change_set: TurnChangeSet,
) -> Result<(), ()> {
    let key = frame_key(&change_set);
    if last.as_ref() == Some(&key) {
        return Ok(());
    }
    *last = Some(key);
    let value = serde_json::to_value(TurnChangeSetReply::Captured(change_set)).map_err(|_| ())?;
    out.try_send(value).map_err(|_| ())
}

/// The frame one pruned Turn retracts with: no files, no counts — the UI
/// retires the Turn's card on it.
fn retraction(chat_id: &str, message_id: &str) -> TurnChangeSet {
    TurnChangeSet {
        chat_id: chat_id.to_string(),
        message_id: message_id.to_string(),
        phase: TurnChangeSetPhase::Final,
        files: Vec::new(),
        additions: 0,
        deletions: 0,
        truncated: false,
        updated_at: chrono::Utc::now(),
    }
}
