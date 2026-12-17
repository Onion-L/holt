//! The task inbox (dynamic-orchestration tech design §3.3 pt 5; slice ①
//! task 07): supplements reach a working task without interrupting its
//! command.
//!
//! Two halves, both keyed by the input id the record already carries:
//!
//! - **Delivery** ([`deliver_supplement`]): the payload lands as the task's
//!   own document before the inbox entry commits (large object first,
//!   §3.2), the send is acknowledged from the receipt, and a drain turn is
//!   queued with the driver so the supplement reaches a round even when
//!   the live run has no boundary left.
//! - **Absorption**: at the end of a complete tool round — the
//!   `prepare_next_turn` hook the run loop already drives for compaction —
//!   the confirmed entries join the History, the transcript, and the next
//!   model request in arrival order, each recorded as absorbed by the
//!   current run ([`absorb_into_live_turn`]). Compaction runs first in the
//!   same hook, so an absorbed supplement lands after the summary and is
//!   never trimmed by it. Where the loop has no boundary left (the last
//!   round ended, or the entry raced the settle), the drain turn
//!   ([`compose_inbox_turn`] + [`mark_drained`]) starts a follow-up round
//!   carrying the still-unprocessed entries — recovery dedupes by the
//!   recorded run, so nothing is delivered twice.
//!
//! Main-chat steering is untouched: the hook's absorption arm exists only
//! for a run whose [`ChatRuntime`] carries a [`TaskRunLink`], and the
//! steering channel stays empty everywhere.

use std::sync::Arc;

use holt_core::agent::types::AgentMessage;
use holt_core::ai::types::{RoleUser, UserContent, UserMessage};
use holt_doc::{MessagePart, MessageRole, SessionMessageEntry};

use crate::agent::{AgentRuntime, ChatRuntime};
use crate::orchestration::driver::TaskTurnRequest;
use crate::orchestration::model::TaskAction;
use crate::orchestration::runtime::{TaskRunLink, TaskRunParams};
use crate::orchestration::store::{DeliveryReceipt, TaskCollection};

/// A supplement send plus whether a `PendingCheck` task stepped into
/// `Reworking` so its drain turn can execute.
pub(crate) struct SupplementOutcome {
    pub(crate) task: holt_proto::ChatTask,
    pub(crate) receipt: DeliveryReceipt,
    pub(crate) queued_rework: bool,
}

/// Deliver a supplement under caller-chosen input id and request id
/// without queueing a drain turn — the review rework path composes its
/// deterministic dedup id, delivers the defect note, commits the verdict,
/// and then queues the drain turn only when the state machine kept the
/// rework runnable. Replays return the original receipt; conflicts are
/// refused without changing the inbox.
pub(crate) fn deliver_with_ids(
    runtime: &Arc<AgentRuntime>,
    root_chat_id: &str,
    task_id: &str,
    request_id: &str,
    input_id: &str,
    payload: &str,
) -> Result<DeliveryReceipt, String> {
    let collection = runtime
        .task_collection(root_chat_id)
        .map_err(|error| error.to_string())?;
    collection
        .snapshot()
        .tasks
        .iter()
        .find(|task| task.task_id == task_id)
        .ok_or_else(|| format!("task {task_id} is not registered in this collection"))?;
    collection
        .write_input_payload(task_id, input_id, payload)
        .map_err(|error| error.to_string())?;
    match collection.deliver_input(request_id, task_id, input_id, payload) {
        Ok(receipt) => {
            if receipt.input_id != input_id {
                collection.remove_input_payload(task_id, input_id);
            }
            Ok(receipt)
        }
        Err(error) => {
            collection.remove_input_payload(task_id, input_id);
            Err(error.to_string())
        }
    }
}

/// Deliver a supplement and transition a `PendingCheck` task to
/// `Reworking` so the queued drain turn will run (shared by user RPC
/// `Send` and main-agent `supplement_task`).
pub(crate) async fn send_supplement(
    runtime: &Arc<AgentRuntime>,
    root_chat_id: &str,
    task_id: &str,
    request_id: &str,
    payload: &str,
    params: TaskRunParams,
) -> Result<SupplementOutcome, String> {
    let receipt =
        deliver_supplement(runtime, root_chat_id, task_id, request_id, payload, params).await?;
    let collection = runtime
        .task_collection(root_chat_id)
        .map_err(|error| error.to_string())?;
    let current = collection
        .snapshot()
        .tasks
        .into_iter()
        .find(|task| task.task_id == receipt.task_id)
        .ok_or_else(|| {
            format!(
                "task {} is not registered in this collection",
                receipt.task_id
            )
        })?;
    // A send on a task waiting for check moves it to Reworking (task 24)
    // so the queued drain turn can start a rework pass on the same
    // objective.
    if current.phase == holt_proto::TaskPhase::PendingCheck {
        let updated = collection
            .apply_task_action(&receipt.task_id, TaskAction::SendRework)
            .map_err(|error| error.to_string())?;
        return Ok(SupplementOutcome {
            task: updated,
            receipt,
            queued_rework: true,
        });
    }
    // A supplement during an in-flight review wins over the old verdict
    // (task 35/36): cancel the review, return from Reviewing to the check,
    // and queue a rework pass on the same task so the new requirement is
    // processed. A late verdict is dropped by the phase/version check.
    if current.phase == holt_proto::TaskPhase::Reviewing {
        crate::orchestration::review::cancel_review(runtime, &receipt.task_id);
        let _ = collection.apply_task_action(&receipt.task_id, TaskAction::ReviewDeferred);
        let updated = collection
            .apply_task_action(&receipt.task_id, TaskAction::SendRework)
            .map_err(|error| error.to_string())?;
        return Ok(SupplementOutcome {
            task: updated,
            receipt,
            queued_rework: true,
        });
    }
    Ok(SupplementOutcome {
        task: current,
        receipt,
        queued_rework: false,
    })
}

/// Deliver one supplement to a task — the entry the RPC slice calls. The
/// send is deduplicated by `requestId` (a replay returns the original
/// receipt and changes nothing), the input is deduplicated by the state
/// machine, and the payload is acknowledged as delivered without
/// interrupting whatever the task is doing. `params` is the send-time
/// resolution of the model pieces, the same shape a turn send resolves —
/// the drain turn queued below runs under it when no absorb boundary
/// reaches the supplement first.
pub(crate) async fn deliver_supplement(
    runtime: &Arc<AgentRuntime>,
    root_chat_id: &str,
    task_id: &str,
    request_id: &str,
    payload: &str,
    params: TaskRunParams,
) -> Result<DeliveryReceipt, String> {
    let collection = runtime
        .task_collection(root_chat_id)
        .map_err(|error| error.to_string())?;
    // Send-side check before anything is written: the task must be
    // registered here. Its access is the record's business — a development
    // run's writes land through the shared-write protection slice (§3.6)
    // and wait on the permission gate.
    collection
        .snapshot()
        .tasks
        .iter()
        .find(|task| task.task_id == task_id)
        .ok_or_else(|| format!("task {task_id} is not registered in this collection"))?;
    let input_id = uuid::Uuid::new_v4().to_string();
    // The payload is the large object: it lands before the inbox entry
    // commits (§3.2), so a failure leaves at most an orphan file — never
    // an entry without its text.
    collection
        .write_input_payload(task_id, &input_id, payload)
        .map_err(|error| error.to_string())?;
    let receipt = match collection.deliver_input(request_id, task_id, &input_id, payload) {
        Ok(receipt) => {
            if receipt.input_id != input_id {
                // A replayed send: the ORIGINAL payload document stands and
                // the receipt answers from it — the bytes just written are
                // a duplicate of an input the record never took, cleaned
                // up best-effort like any orphan.
                collection.remove_input_payload(task_id, &input_id);
            }
            receipt
        }
        Err(error) => {
            // A replayed or conflicting request took no inbox entry: the
            // bytes just written are an orphan, cleaned up best-effort.
            collection.remove_input_payload(task_id, &input_id);
            return Err(error.to_string());
        }
    };
    if receipt.input_id == input_id
        && let Ok(table) = runtime.task_driver(root_chat_id)
    {
        // No absorb boundary may be left in the live run — the round in
        // flight could be its last, and a settle racing a delivery routes
        // the record to waiting-with-unprocessed-inputs. The queued drain
        // turn turns the supplement into a follow-up round after the run
        // settles, and skips itself when the boundary did absorb it.
        if let Err(error) = table.enqueue_inbox_turn(task_id, params) {
            tracing::warn!(
                target: "holt::orchestration",
                task_id = %task_id,
                %error,
                "a delivered supplement could not queue its follow-up turn"
            );
        }
    }
    Ok(receipt)
}

/// Absorb the task's unprocessed supplements into a LIVE turn at a
/// tool-round boundary (called from the run loop's `prepare_next_turn`
/// hook). Each entry is recorded as absorbed by the task's current run
/// first — the record leads, so a recovery replay can never double-deliver;
/// the mirror cost of leading with the record is a crash in the window
/// before the History append, which strands a supplement the record shows
/// as absorbed (its payload document stays on disk, the conversation
/// continues without it) — then persisted into the History and the
/// transcript, and returned for the next model request in arrival order.
/// Entries whose record refuses (a stop was requested: there is no next
/// request to absorb at) or whose payload is unreadable stay delivered.
pub(crate) fn absorb_into_live_turn(
    runtime: &AgentRuntime,
    link: &TaskRunLink,
    chat: &ChatRuntime,
) -> Vec<AgentMessage> {
    let task_id = chat.chat_id.as_str();
    let Ok(collection) = runtime.task_collection(&link.root_chat_id) else {
        tracing::warn!(
            target: "holt::orchestration",
            task_id,
            "the task's collection is unavailable; its supplements stay delivered"
        );
        return Vec::new();
    };
    let snapshot = collection.snapshot();
    let Some(task) = snapshot.tasks.iter().find(|task| task.task_id == task_id) else {
        tracing::warn!(
            target: "holt::orchestration",
            task_id,
            "the running task vanished from its collection; its supplements stay delivered"
        );
        return Vec::new();
    };
    // BeginRun precedes the run, so a live turn's record carries the run
    // id the absorption names; the state machine refuses anything else.
    let Some(run_id) = task.run_id.clone() else {
        tracing::warn!(
            target: "holt::orchestration",
            task_id,
            "a task turn is running without a recorded run id; supplements stay delivered"
        );
        return Vec::new();
    };
    let pending: Vec<String> = task
        .inbox
        .iter()
        .filter(|input| input.applied_in_run.is_none())
        .map(|input| input.input_id.clone())
        .collect();
    let mut absorbed = Vec::with_capacity(pending.len());
    for input_id in pending {
        let payload = match collection.input_payload(task_id, &input_id) {
            Ok(Some(payload)) => payload,
            Ok(None) => {
                tracing::warn!(
                    target: "holt::orchestration",
                    task_id = %task_id,
                    input_id = %input_id,
                    "a delivered supplement's payload document is missing; it stays delivered"
                );
                continue;
            }
            Err(error) => {
                tracing::warn!(
                    target: "holt::orchestration",
                    task_id = %task_id,
                    input_id = %input_id,
                    %error,
                    "a delivered supplement's payload could not be read; it stays delivered"
                );
                continue;
            }
        };
        if let Err(error) = collection.apply_task_action(
            task_id,
            TaskAction::MarkInputProcessed {
                input_id: input_id.clone(),
                run_id: run_id.clone(),
            },
        ) {
            // A stop that raced in, or a phase that moved: nothing is in
            // flight to absorb at any more — the rest stay delivered for
            // the explicit continue or the next run.
            tracing::warn!(
                target: "holt::orchestration",
                task_id = %task_id,
                input_id = %input_id,
                %error,
                "a supplement could not be absorbed into the live run; it stays delivered"
            );
            break;
        }
        let message = supplement_message(&payload);
        // Disk first, then the transcript: the History carries the entry
        // even if the process dies before the transcript line lands.
        chat.append_history(message.clone());
        land_supplement_entry(runtime, chat, &input_id, &payload);
        absorbed.push(message);
    }
    absorbed
}

/// The supplements still unprocessed: their input ids and payload texts,
/// in arrival order.
#[derive(Debug)]
pub(crate) struct Drainable {
    pub(crate) input_ids: Vec<String>,
    pub(crate) payloads: Vec<String>,
}

/// The task's still-unprocessed supplements, in arrival order. `None`
/// when there is nothing left — the live run already absorbed everything
/// at a round boundary.
pub(crate) fn drainable(
    collection: &TaskCollection,
    task_id: &str,
) -> Result<Option<Drainable>, String> {
    let snapshot = collection.snapshot();
    let Some(task) = snapshot.tasks.iter().find(|task| task.task_id == task_id) else {
        return Err(format!(
            "task {task_id} is not registered in this collection"
        ));
    };
    let mut drainable = Drainable {
        input_ids: Vec::new(),
        payloads: Vec::new(),
    };
    for input in task
        .inbox
        .iter()
        .filter(|input| input.applied_in_run.is_none())
    {
        match collection.input_payload(task_id, &input.input_id) {
            Ok(Some(payload)) => {
                drainable.input_ids.push(input.input_id.clone());
                drainable.payloads.push(payload);
            }
            Ok(None) => tracing::warn!(
                target: "holt::orchestration",
                task_id = %task_id,
                input_id = %input.input_id,
                "a delivered supplement's payload document is missing; it stays delivered"
            ),
            Err(error) => return Err(error.to_string()),
        }
    }
    if drainable.input_ids.is_empty() {
        return Ok(None);
    }
    Ok(Some(drainable))
}

/// Compose the driver's drain turn: one round whose prompt carries every
/// supplement still unprocessed, in arrival order. The composition runs at
/// pop time — after the previous run settled — so a supplement the live
/// run already absorbed is never re-sent. On a task that has never run
/// (empty History — the shape a first send takes, and a first send's
/// concurrent retry replays the receipt instead of adding a second entry)
/// the payloads ARE the opening ask, not a supplement note.
pub(crate) fn compose_inbox_turn(
    collection: &TaskCollection,
    task_id: &str,
    params: TaskRunParams,
) -> Result<Option<(TaskTurnRequest, Vec<String>)>, String> {
    let Some(drainable) = drainable(collection, task_id)? else {
        return Ok(None);
    };
    let fresh = collection
        .task_history(task_id)
        .map_err(|error| error.to_string())?
        .is_empty();
    // What the inputs are depends on what the task was doing when they
    // arrived: the first ask opens the conversation, a message that lands
    // on a conversation at rest continues it verbatim (nothing was working,
    // so nothing is framed as a late supplement — the ordinary follow-up of
    // a side chat), and only a run in flight has supplements to carry.
    // A task parked on its own question is at rest for this purpose
    // (task 21): nothing is working, so its answer — or a message typed
    // instead of one — is the user's next turn, verbatim.
    let at_rest = collection
        .snapshot()
        .tasks
        .into_iter()
        .find(|task| task.task_id == task_id)
        .is_some_and(|task| {
            task.phase.is_at_rest()
                || matches!(
                    task.waiting_for,
                    Some(holt_proto::TaskWaitReason::Question { card_id: _ })
                )
        });
    let instruction = if fresh || at_rest {
        opening_instruction(&drainable.payloads)
    } else {
        supplement_instruction(&drainable.payloads)
    };
    Ok(Some((
        TaskTurnRequest {
            instruction,
            background: None,
            params,
        },
        drainable.input_ids,
    )))
}

/// Record the drained inputs as absorbed by the run that carries them —
/// they are that run's prompt now, and the record is what a recovery
/// replay dedupes against (§3.2: 启动前先落盘 runId 和本轮输入). Called
/// after `BeginRun` landed, before the run starts. A stop that raced in
/// between refuses the record mid-list: the state machine has no unmark,
/// so the inputs recorded before the refusal stay recorded (recovery
/// will not re-deliver them; their payload documents remain on disk)
/// while the rest stay delivered — the caller abandons the turn and
/// closes the stop.
pub(crate) fn mark_drained(
    runtime: &AgentRuntime,
    root_chat_id: &str,
    task_id: &str,
    run_id: &str,
    input_ids: &[String],
) -> Result<(), String> {
    let collection = runtime
        .task_collection(root_chat_id)
        .map_err(|error| error.to_string())?;
    for input_id in input_ids {
        collection
            .apply_task_action(
                task_id,
                TaskAction::MarkInputProcessed {
                    input_id: input_id.clone(),
                    run_id: run_id.to_string(),
                },
            )
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// The user message an absorbed supplement becomes: the payload verbatim,
/// in the task's own conversation.
fn supplement_message(payload: &str) -> AgentMessage {
    AgentMessage::User(UserMessage {
        role: RoleUser,
        timestamp: chrono::Utc::now().timestamp_millis(),
        content: UserContent::Text(payload.to_string()),
    })
}

/// The follow-up turn's prompt for supplements no round boundary reached:
/// the texts in arrival order, framed as the continuation they are.
fn supplement_instruction(payloads: &[String]) -> String {
    let mut text = String::from(
        "Supplements arrived while the previous run was still working; they are \
         reproduced below in arrival order. Carry on with them applied.\n",
    );
    for payload in payloads {
        text.push_str("\n---\n");
        text.push_str(payload.trim());
        text.push('\n');
    }
    text
}

/// The opening turn's prompt on a task that has never run — and the
/// follow-up turn's on a conversation at rest: the send's own text,
/// verbatim — one ask is one ask, not a supplement note.
/// Several payloads (delivered before the first run admitted) ride in
/// arrival order, separated, with no "arrived while working" framing —
/// nothing was working.
fn opening_instruction(payloads: &[String]) -> String {
    payloads
        .iter()
        .map(|payload| payload.trim())
        .collect::<Vec<_>>()
        .join("\n---\n")
}

/// The absorbed supplement's transcript entry: a user row of its own, so
/// the document shows what reached the model mid-run. The run's one entry
/// keeps streaming above it — the History holds the model-facing order.
fn land_supplement_entry(
    runtime: &AgentRuntime,
    chat: &ChatRuntime,
    input_id: &str,
    payload: &str,
) {
    if chat.is_removed() {
        return;
    }
    let entry_id = format!("inbox-{input_id}");
    chat.transcript
        .write()
        .unwrap_or_else(|error| error.into_inner())
        .push(SessionMessageEntry {
            id: entry_id.clone(),
            role: MessageRole::User,
            parts: vec![MessagePart::Text {
                id: "t0".into(),
                text: payload.to_string(),
            }],
            created_at: chrono::Utc::now().timestamp_millis(),
            device_id: runtime.device_id.clone(),
            status: None,
            continuation_of: None,
        });
    chat.persist_entry(&entry_id);
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::Duration;

    use serde_json::json;

    use crate::test_rpc::{Fixture, ScriptedProvider, ScriptedReply};
    use holt_proto::{TaskAccess, TaskCreator, TaskPhase, TaskSeed, TaskSource};
    use holt_rpc::{RpcReply, RpcService as _};

    const ROOT: &str = "chat-1";
    /// How long "nothing arrives" waits before passing (the terminal-event
    /// module's shape): the bounded absence window.
    const NO_EVENT: Duration = Duration::from_millis(300);
    const WAIT: Duration = Duration::from_secs(10);
    const WARMUP: &str = "warm the chat cwd";
    const ASK: &str = "Where is the search box placement decided?";
    const SUPPLEMENT_1: &str = "Also cover the pinyin input variant, please.";
    const SUPPLEMENT_2: &str = "And keep the sidebar entry reachable from settings.";

    fn seed(title: &str) -> TaskSeed {
        TaskSeed {
            title: title.into(),
            source: TaskSource::Root,
            source_revision: 0,
            created_by: TaskCreator::User,
            access: TaskAccess::Investigation,
            managed: false,
            objective: format!("{title} objective"),
            criteria: vec![],
            depends_on: vec![],
        }
    }

    /// The send-time resolution of a delivery's model pieces — the shape
    /// the RPC slice resolves at send time.
    async fn delivery_params(engine: &crate::LocalEngine) -> TaskRunParams {
        let (model, api_key) = engine
            .service
            .providers
            .model_with_key("openai", "openai/gpt-5.4")
            .await;
        TaskRunParams {
            model: model.unwrap(),
            api_key: api_key.expect("fixture pins the key"),
            reasoning: None,
            search_backend: None,
            skills: engine.service.skills.clone(),
        }
    }

    fn collection(engine: &crate::LocalEngine) -> Arc<TaskCollection> {
        engine.service.runtime.task_collection(ROOT).unwrap()
    }

    fn task_record(engine: &crate::LocalEngine, task_id: &str) -> holt_proto::ChatTask {
        collection(engine)
            .snapshot()
            .tasks
            .into_iter()
            .find(|task| task.task_id == task_id)
            .unwrap_or_else(|| panic!("task {task_id} missing from the collection"))
    }

    async fn deliver(
        engine: &crate::LocalEngine,
        task_id: &str,
        request_id: &str,
        payload: &str,
    ) -> DeliveryReceipt {
        crate::orchestration::inbox::deliver_supplement(
            &engine.service.runtime,
            ROOT,
            task_id,
            request_id,
            payload,
            delivery_params(engine).await,
        )
        .await
        .unwrap()
    }

    /// One ordinary Turn parks the project directory on the root chat —
    /// the cwd a task turn follows. The Turn's terminal event is the
    /// settle signal.
    async fn warm_chat(engine: &crate::LocalEngine, fixture: &Fixture) {
        let RpcReply::Stream(mut events) = engine
            .handle(holt_rpc::methods::WATCH_TURN_TERMINAL_EVENTS, json!({}))
            .await
            .unwrap()
        else {
            panic!("WatchTurnTerminalEvents did not return a stream");
        };
        crate::test_rpc::run_prompt(engine, ROOT, &fixture.cwd(), WARMUP).await;
        let frame = crate::test_rpc::next_frame(&mut events).await;
        assert_eq!(frame["outcome"], "succeeded", "{frame}");
    }

    async fn wait_progress(rx: &mut tokio::sync::watch::Receiver<u32>, count: u32) {
        while *rx.borrow() < count {
            tokio::time::timeout(WAIT, rx.changed())
                .await
                .expect("timed out waiting for the driver's progress")
                .expect("the driver dropped the progress watch");
        }
    }

    /// The collection frame's version is the commit counter: waiting past a
    /// baseline is the deterministic signal that a delivery's commits
    /// landed.
    async fn wait_frame_version(engine: &crate::LocalEngine, beyond: u64) -> u64 {
        let deadline = std::time::Instant::now() + WAIT;
        loop {
            let version = collection(engine).snapshot().version;
            if version > beyond {
                return version;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the frame version never moved past {beyond} (saw {version})"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// The bounded absence window: no model request may join the `count`
    /// already seen.
    async fn assert_no_new_requests(provider: &ScriptedProvider, count: usize) {
        let deadline = tokio::time::Instant::now() + NO_EVENT;
        while tokio::time::Instant::now() < deadline {
            assert_eq!(
                provider.requests().len(),
                count,
                "an unexpected model request joined the {count} already seen"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn occurrences(haystack: &[String], needle: &str) -> Vec<usize> {
        haystack
            .iter()
            .enumerate()
            .filter(|(_, text)| text.contains(needle))
            .map(|(index, _)| index)
            .collect()
    }

    /// AC-1: two supplements appended while a turn holds (the gated reply
    /// stands in for the suspended command — the shape under test is "the
    /// turn is mid-flight and must not be cancelled") are absorbed at the
    /// next round boundary in arrival order, each exactly once; the run
    /// completes instead of being interrupted; the queued drain turns
    /// their delivery kicked skip without a model request.
    #[tokio::test]
    async fn orchestration_inbox_two_supplements_added_mid_run_reach_the_next_round_once_in_order()
    {
        let fixture = Fixture::new();
        // The absorbed supplements become the round-two request's trailing
        // user message, so its reply draws from the shared script (the
        // chat script keys on the turn's ask alone).
        let (provider, resume) = ScriptedProvider::new(vec![
            ScriptedReply::text("warm answer"),
            ScriptedReply::text("round two answer"),
        ])
        .with_chat_script(
            ASK,
            vec![ScriptedReply::tool_call("t1", "ls", json!({"path": "."}))],
        )
        .with_paused_reply(1);
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        warm_chat(&engine, &fixture).await;
        let task = collection(&engine)
            .create_task(seed("Search box"), b"")
            .unwrap();
        let table = engine.service.runtime.task_driver(ROOT).unwrap();
        table
            .enqueue_turn(
                &task.task_id,
                crate::orchestration::driver::TaskTurnRequest {
                    instruction: ASK.to_string(),
                    background: None,
                    params: delivery_params(&engine).await,
                },
            )
            .unwrap();
        let mut progress = table.subscribe_turns(&task.task_id).unwrap();
        // Round one's reply parks: the turn is mid-flight.
        crate::test_rpc::wait_for_requests(&provider, 2).await;
        assert_eq!(
            task_record(&engine, &task.task_id).phase,
            TaskPhase::Running,
            "the turn must be running while the supplements arrive"
        );
        let baseline = collection(&engine).snapshot().version;

        // Two supplements, appended consecutively, in order.
        let receipt_1 = deliver(&engine, &task.task_id, "req-1", SUPPLEMENT_1).await;
        assert_eq!(receipt_1.input_id.matches('-').count(), 4, "engine-minted");
        let receipt_2 = deliver(&engine, &task.task_id, "req-2", SUPPLEMENT_2).await;
        assert_ne!(receipt_1.input_id, receipt_2.input_id);
        wait_frame_version(&engine, baseline).await;
        let delivered = task_record(&engine, &task.task_id);
        assert_eq!(delivered.phase, TaskPhase::Running, "{delivered:?}");
        assert_eq!(delivered.unprocessed_inputs(), 2, "{delivered:?}");

        // The turn is not terminated: the gate opens, round one's tool
        // call runs, and the next round carries both supplements in
        // order, each exactly once.
        resume.notify_one();
        crate::test_rpc::wait_for_requests(&provider, 3).await;
        wait_progress(&mut progress, 1).await;
        table.wait_idle(&task.task_id).await;
        let summarized = crate::test_rpc::summarize(&provider.requests()[2].messages);
        let seen_1 = occurrences(&summarized, SUPPLEMENT_1);
        let seen_2 = occurrences(&summarized, SUPPLEMENT_2);
        assert_eq!(seen_1.len(), 1, "supplement one seen once: {summarized:?}");
        assert_eq!(seen_2.len(), 1, "supplement two seen once: {summarized:?}");
        assert!(
            seen_1[0] < seen_2[0],
            "arrival order kept in the model input: {summarized:?}"
        );
        assert!(
            summarized.iter().any(|text| text.contains("toolresult:t1")),
            "the round-one tool result must precede the supplements: {summarized:?}"
        );
        assert!(
            summarized.iter().any(|text| text.contains(ASK)),
            "the turn's own ask stays in the replayed context: {summarized:?}"
        );

        // The run completed — never interrupted — and both inputs are
        // recorded as absorbed by its run.
        let settled = task_record(&engine, &task.task_id);
        assert_eq!(settled.phase, TaskPhase::Idle, "{settled:?}");
        assert!(
            matches!(
                settled.outcome,
                Some(holt_proto::TaskOutcome::Completed { .. })
            ),
            "{settled:?}"
        );
        assert_eq!(settled.unprocessed_inputs(), 0, "{settled:?}");
        let run_id = match &settled.outcome {
            Some(holt_proto::TaskOutcome::Completed { run_id }) => run_id.clone(),
            other => panic!("expected a completed run, got {other:?}"),
        };
        for input in &settled.inbox {
            assert_eq!(
                input.applied_in_run.as_deref(),
                Some(run_id.as_str()),
                "{input:?}"
            );
        }

        // The task's History holds both supplements once, in order, after
        // the round-one tool result and before the final answer.
        let history = collection(&engine)
            .task_history(&task.task_id)
            .unwrap()
            .iter()
            .map(|message| serde_json::to_string(message).unwrap())
            .collect::<Vec<_>>();
        let history_1 = occurrences(&history, SUPPLEMENT_1);
        let history_2 = occurrences(&history, SUPPLEMENT_2);
        assert_eq!(history_1.len(), 1, "once in the record: {history:?}");
        assert_eq!(history_2.len(), 1, "once in the record: {history:?}");
        assert!(history_1[0] < history_2[0], "{history:?}");

        // The drain turns the two deliveries kicked skipped: nothing
        // unprocessed by the time they popped, so no request joined.
        assert_no_new_requests(&provider, 3).await;

        // A collection reopened from disk (the after-a-restart read)
        // drains nothing: the recorded absorptions are the recovery dedupe.
        let reopened = TaskCollection::open(fixture.data_dir.path(), ROOT).unwrap();
        let drained = crate::orchestration::inbox::drainable(&reopened, &task.task_id).unwrap();
        assert!(
            drained.is_none(),
            "recovery must not re-deliver: {drained:?}"
        );

        // The transcript document carries each absorbed supplement as its
        // own user row under the stable `inbox-<inputId>` id, and the
        // replay from disk — the same load a task-message watch reads —
        // shows them as standalone user rows, idempotently.
        let task_dir = collection(&engine).task_dir_path(&task.task_id).unwrap();
        let transcript = crate::store::load_transcript(&task_dir, &task.task_id)
            .expect("the task transcript replays");
        for (receipt, payload) in [(&receipt_1, SUPPLEMENT_1), (&receipt_2, SUPPLEMENT_2)] {
            let entry = transcript
                .iter()
                .find(|entry| entry.id == format!("inbox-{}", receipt.input_id))
                .unwrap_or_else(|| {
                    panic!(
                        "the absorbed supplement's transcript row is missing: {:?}",
                        transcript
                            .iter()
                            .map(|entry| entry.id.clone())
                            .collect::<Vec<_>>()
                    )
                });
            assert_eq!(entry.role, MessageRole::User, "{entry:?}");
            assert!(
                entry
                    .parts
                    .iter()
                    .any(|part| matches!(part, MessagePart::Text { text, .. } if text == payload)),
                "{entry:?}"
            );
        }
        let replayed = crate::store::load_transcript(&task_dir, &task.task_id).unwrap();
        assert_eq!(
            replayed.len(),
            transcript.len(),
            "replaying the log must not duplicate the inbox rows"
        );
    }

    /// One History message's position marker for the order assertions.
    fn history_marker(message: &AgentMessage) -> &'static str {
        match message {
            AgentMessage::User(user) => match &user.content {
                UserContent::Text(text) if text.contains(ASK) => "ask",
                UserContent::Text(text) if text.contains(SUPPLEMENT_1) => "supplement",
                _ => "user",
            },
            AgentMessage::Assistant(assistant) => {
                if assistant.content.iter().any(|content| {
                    matches!(
                        content,
                        holt_core::ai::types::AssistantContent::ToolCall(call) if call.id == "t1"
                    )
                }) {
                    "round1"
                } else {
                    "round2"
                }
            }
            AgentMessage::ToolResult(result) if result.tool_call_id == "t1" => "result",
            _ => "other",
        }
    }

    /// The absorbed supplement sits BETWEEN the rounds in the run
    /// environment's own in-memory History: the end-of-run consolidation
    /// (`base.history` + the run's messages from `consumed` on) must
    /// splice it where the model saw it, matching the file the disk
    /// already carries in per-message order. This is the projection a
    /// holder of the task runtime reads.
    #[tokio::test]
    async fn orchestration_inbox_the_absorbed_supplement_sits_between_rounds_in_the_runtime_history()
     {
        let fixture = Fixture::new();
        let provider = ScriptedProvider::new(vec![
            // The warmup, then the post-absorption round's reply (the
            // trailing user message is the supplement, so it draws from
            // the shared script).
            ScriptedReply::text("warm answer"),
            ScriptedReply::text("round two answer"),
        ])
        .with_chat_script(
            ASK,
            vec![ScriptedReply::tool_call("t1", "ls", json!({"path": "."}))],
        );
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        let collection = collection(&engine);
        let task = collection.create_task(seed("Search box"), b"").unwrap();

        // The record leads the run: a live run id and a delivered
        // supplement are in place before the turn starts, so the boundary
        // absorption has something to absorb with nothing racing.
        let input_id = uuid::Uuid::new_v4().to_string();
        collection
            .write_input_payload(&task.task_id, &input_id, SUPPLEMENT_1)
            .unwrap();
        collection
            .deliver_input("req-1", &task.task_id, &input_id, SUPPLEMENT_1)
            .unwrap();
        use crate::orchestration::model::TaskAction;
        collection
            .apply_task_action(
                &task.task_id,
                TaskAction::BeginRun {
                    run_id: "run-1".into(),
                },
            )
            .unwrap();

        // The run environment is built the way the run slice builds it —
        // but this test HOLDS the runtime, so the in-memory History the
        // settle produces is directly observable.
        let runtime = engine.service.runtime.clone();
        let task_dir = collection.task_dir_path(&task.task_id).unwrap();
        let mut task_chat =
            crate::agent::ChatRuntime::load(&task_dir, &task.task_id, &runtime.device_id);
        task_chat.task = Some(Arc::new(crate::orchestration::runtime::TaskRunLink::of(
            &task,
            ROOT.to_string(),
            None,
        )));
        let task_chat = Arc::new(task_chat);
        let (model, api_key) = engine
            .service
            .providers
            .model_with_key("openai", "openai/gpt-5.4")
            .await;
        let end = crate::agent::run_agent_command(crate::agent::AgentRun {
            runtime: runtime.clone(),
            chat_id: task.task_id.clone(),
            chat: task_chat.clone(),
            prompt: ASK.to_string(),
            cwd: fixture.cwd(),
            reasoning: None,
            model: model.unwrap(),
            api_key: api_key.expect("fixture pins the key"),
            timestamp: chrono::Utc::now().timestamp_millis(),
            cancel: tokio_util::sync::CancellationToken::new(),
            skills: engine.service.skills.clone(),
            invocation: Vec::new(),
            permission_mode: holt_proto::PermissionMode::default(),
            plan_mode: false,
            provider_mode: false,
            search_backend: None,
            providers: None,
            attribution: None,
            stream_fn: runtime.stream_fn.clone(),
            resume: false,
            workflow_requested: false,
            // A task run never carries the main agent's dispatch surface.
            dispatch: false,
            background: Vec::new(),
        })
        .await;
        assert!(matches!(end, crate::agent::TurnEnd::Succeeded));

        // The absorption did happen at the boundary — the second request
        // carries the supplement — otherwise the order assertions below
        // would pass vacuously.
        assert_eq!(provider.requests().len(), 2, "one boundary, one next round");
        assert!(
            crate::test_rpc::summarize(&provider.requests()[1].messages)
                .iter()
                .any(|text| text.contains(SUPPLEMENT_1)),
            "the supplement was not absorbed into the next round"
        );

        // The runtime History keeps the model's order — ask, round one,
        // its result, the supplement, the reply — exactly the file's
        // order.
        let memory: Vec<&str> = task_chat
            .history
            .read()
            .unwrap()
            .iter()
            .map(history_marker)
            .collect();
        let disk: Vec<&str> = collection
            .task_history(&task.task_id)
            .unwrap()
            .iter()
            .map(history_marker)
            .collect();
        assert_eq!(
            memory,
            vec!["ask", "round1", "result", "supplement", "round2"],
            "in-memory History order after the settle: {memory:?}"
        );
        assert_eq!(disk, memory, "the runtime projection must match the file");
    }

    /// One History message's position marker for the overflow-continue
    /// order assertions (the compacted base's retained tail varies, so the
    /// test asserts occurrence counts and relative positions, not a fixed
    /// sequence).
    fn continuation_marker(message: &AgentMessage) -> &'static str {
        match message {
            AgentMessage::Custom(custom) if custom.role == "compactionSummary" => "summary",
            AgentMessage::User(user) => match &user.content {
                UserContent::Text(text) if text.contains(ASK) => "ask",
                UserContent::Text(text) if text.contains(SUPPLEMENT_1) => "supplement",
                _ => "user",
            },
            AgentMessage::Assistant(assistant) => {
                if assistant.content.iter().any(|content| {
                    matches!(
                        content,
                        holt_core::ai::types::AssistantContent::ToolCall(call) if call.id == "c1"
                    )
                }) {
                    "cont1"
                } else {
                    "final"
                }
            }
            AgentMessage::ToolResult(result) if result.tool_call_id == "c1" => "contresult",
            _ => "other",
        }
    }

    /// An absorption at a boundary of an OVERFLOW-CONTINUED loop keeps the
    /// run's final message table in order: the continued loop's hooks see
    /// its own fresh message list while the settle splices the
    /// concatenated table, so the supplement must land after the continued
    /// round it followed — never duplicated ahead of it, never stranding
    /// the continued prefix — and the runtime projection must equal the
    /// file.
    #[tokio::test]
    async fn orchestration_inbox_an_absorption_in_an_overflow_continued_loop_keeps_the_table_order()
    {
        let fixture = Fixture::new();
        // The shared script serves the summary request and the continued
        // loop's rounds (neither carries the turn's ask as its trailing
        // user message): summary, the continued tool round, the reply.
        let provider = ScriptedProvider::new(vec![
            ScriptedReply::text("recovery summary"),
            ScriptedReply::tool_call("c1", "ls", json!({"path": "."})),
            ScriptedReply::text("the recovered turn"),
        ])
        .with_chat_script(
            ASK,
            vec![ScriptedReply::Failed(
                "The input is too long: prompt is too long for the requested model".into(),
            )],
        );
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        let collection = collection(&engine);
        let task = collection.create_task(seed("Search box"), b"").unwrap();
        let input_id = uuid::Uuid::new_v4().to_string();
        collection
            .write_input_payload(&task.task_id, &input_id, SUPPLEMENT_1)
            .unwrap();
        collection
            .deliver_input("req-1", &task.task_id, &input_id, SUPPLEMENT_1)
            .unwrap();
        use crate::orchestration::model::TaskAction;
        collection
            .apply_task_action(
                &task.task_id,
                TaskAction::BeginRun {
                    run_id: "run-1".into(),
                },
            )
            .unwrap();

        let runtime = engine.service.runtime.clone();
        let task_dir = collection.task_dir_path(&task.task_id).unwrap();
        let mut task_chat =
            crate::agent::ChatRuntime::load(&task_dir, &task.task_id, &runtime.device_id);
        task_chat.task = Some(Arc::new(crate::orchestration::runtime::TaskRunLink::of(
            &task,
            ROOT.to_string(),
            None,
        )));
        let task_chat = Arc::new(task_chat);
        let (model, api_key) = engine
            .service
            .providers
            .model_with_key("openai", "openai/gpt-5.4")
            .await;
        let end = crate::agent::run_agent_command(crate::agent::AgentRun {
            runtime: runtime.clone(),
            chat_id: task.task_id.clone(),
            chat: task_chat.clone(),
            prompt: ASK.to_string(),
            cwd: fixture.cwd(),
            reasoning: None,
            model: model.unwrap(),
            api_key: api_key.expect("fixture pins the key"),
            timestamp: chrono::Utc::now().timestamp_millis(),
            cancel: tokio_util::sync::CancellationToken::new(),
            skills: engine.service.skills.clone(),
            invocation: Vec::new(),
            permission_mode: holt_proto::PermissionMode::default(),
            plan_mode: false,
            provider_mode: false,
            search_backend: None,
            providers: None,
            attribution: None,
            stream_fn: runtime.stream_fn.clone(),
            resume: false,
            workflow_requested: false,
            // A task run never carries the main agent's dispatch surface.
            dispatch: false,
            background: Vec::new(),
        })
        .await;
        assert!(matches!(end, crate::agent::TurnEnd::Succeeded));

        // The shape under test actually ran: the rejected request, the
        // summary request, the continued tool round, and the round after
        // the absorption.
        let requests = provider.requests();
        assert_eq!(requests.len(), 4, "overflow, summary, cont round, reply");
        let absorbed_request = &requests[3];
        let summarized = crate::test_rpc::summarize(&absorbed_request.messages);
        assert!(
            summarized.iter().any(|text| text.contains("toolresult:c1")),
            "the continued round's result must precede the absorption: {summarized:?}"
        );
        assert!(
            summarized.iter().any(|text| text.contains(SUPPLEMENT_1)),
            "the supplement was not absorbed into the continued loop's next round"
        );

        // The runtime History: every message exactly once, the supplement
        // between the continued round it followed and its reply.
        let memory: Vec<&str> = task_chat
            .history
            .read()
            .unwrap()
            .iter()
            .map(continuation_marker)
            .collect();
        let count = |marker: &str| memory.iter().filter(|seen| **seen == marker).count();
        assert_eq!(
            count("cont1"),
            1,
            "the continued round must appear once: {memory:?}"
        );
        assert_eq!(
            count("contresult"),
            1,
            "the continued result must appear once: {memory:?}"
        );
        assert_eq!(
            count("supplement"),
            1,
            "the supplement must appear once: {memory:?}"
        );
        let position = |marker: &str| {
            memory
                .iter()
                .position(|seen| *seen == marker)
                .unwrap_or_else(|| panic!("{marker} missing from the runtime History: {memory:?}"))
        };
        assert!(
            position("supplement") > position("contresult"),
            "the supplement must follow the continued round it was absorbed after: {memory:?}"
        );
        assert!(
            position("supplement") < position("final"),
            "the supplement must precede the reply that answers it: {memory:?}"
        );

        // The runtime projection must match the file.
        let disk: Vec<&str> = collection
            .task_history(&task.task_id)
            .unwrap()
            .iter()
            .map(continuation_marker)
            .collect();
        assert_eq!(disk, memory, "the runtime projection must match the file");
    }

    /// AC-2, last round: a supplement delivered during the final round —
    /// no absorb boundary is left — is not lost: the settle routes the
    /// record to waiting-with-unprocessed-inputs and the drain turn runs
    /// it as a follow-up round, exactly once.
    #[tokio::test]
    async fn orchestration_inbox_a_supplement_during_the_last_round_runs_a_follow_up_turn() {
        let fixture = Fixture::new();
        let gate = Arc::new(tokio::sync::Notify::new());
        let provider = ScriptedProvider::new(vec![
            // The warmup, then the follow-up turn's reply (the shared
            // script the composed drain prompt falls back to).
            ScriptedReply::text("warm answer"),
            ScriptedReply::text("supplement handled"),
        ])
        .with_chat_script(
            ASK,
            vec![
                ScriptedReply::tool_call("t1", "ls", json!({"path": "."})),
                ScriptedReply::gated(gate.clone(), "final answer"),
            ],
        );
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        warm_chat(&engine, &fixture).await;
        let task = collection(&engine)
            .create_task(seed("Search box"), b"")
            .unwrap();
        let table = engine.service.runtime.task_driver(ROOT).unwrap();
        table
            .enqueue_turn(
                &task.task_id,
                crate::orchestration::driver::TaskTurnRequest {
                    instruction: ASK.to_string(),
                    background: None,
                    params: delivery_params(&engine).await,
                },
            )
            .unwrap();
        let mut progress = table.subscribe_turns(&task.task_id).unwrap();
        // The final round's request is in flight with its reply held:
        // nothing can absorb a supplement from here on.
        crate::test_rpc::wait_for_requests(&provider, 3).await;
        let baseline = collection(&engine).snapshot().version;
        deliver(&engine, &task.task_id, "req-1", SUPPLEMENT_1).await;
        wait_frame_version(&engine, baseline).await;

        // The final reply ends the run with the supplement unprocessed —
        // the old objective's completion routes through the inbox (§3.2),
        // and the drain turn queued at delivery carries it as a follow-up.
        gate.notify_one();
        wait_progress(&mut progress, 2).await;
        table.wait_idle(&task.task_id).await;
        crate::test_rpc::wait_for_requests(&provider, 4).await;

        // The follow-up request carried the supplement exactly once — as
        // the turn's prompt, after the first run's exchange.
        let follow_up = &provider.requests()[3];
        let summarized = crate::test_rpc::summarize(&follow_up.messages);
        let seen = occurrences(&summarized, SUPPLEMENT_1);
        assert_eq!(
            seen.len(),
            1,
            "delivered once, answered once: {summarized:?}"
        );
        assert!(
            summarized.iter().any(|text| text.contains("toolresult:t1")),
            "the follow-up turn read the first run's exchange: {summarized:?}"
        );
        assert!(
            summarized.iter().any(|text| text.contains("final answer")),
            "the follow-up turn read the first run's reply: {summarized:?}"
        );

        // Exactly one absorption record, naming the follow-up run.
        let settled = task_record(&engine, &task.task_id);
        assert_eq!(settled.phase, TaskPhase::Idle, "{settled:?}");
        assert_eq!(settled.unprocessed_inputs(), 0, "{settled:?}");
        let follow_up_run = match &settled.outcome {
            Some(holt_proto::TaskOutcome::Completed { run_id }) => run_id.clone(),
            other => panic!("expected the follow-up run completed, got {other:?}"),
        };
        assert_eq!(
            settled.inbox[0].applied_in_run.as_deref(),
            Some(follow_up_run.as_str()),
            "{settled:?}"
        );

        // The task History holds the supplement once (the follow-up
        // turn's prompt), never twice.
        let history = collection(&engine)
            .task_history(&task.task_id)
            .unwrap()
            .iter()
            .map(|message| serde_json::to_string(message).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            occurrences(&history, SUPPLEMENT_1).len(),
            1,
            "recovery must not re-deliver: {history:?}"
        );
    }

    /// AC-2, compaction window: a supplement delivered while the mid-turn
    /// compaction request is in flight is not lost — the hook absorbs it
    /// AFTER the summary, so it lands after the compacted context, is the
    /// last thing the next request carries, and is recorded as absorbed.
    #[tokio::test]
    async fn orchestration_inbox_a_supplement_delivered_during_a_mid_turn_compaction_is_not_lost() {
        fn overflowing_usage() -> holt_core::ai::types::Usage {
            holt_core::ai::types::Usage {
                input: 260_000,
                output: 500,
                total_tokens: 260_500,
                ..crate::test_rpc::fixed_usage()
            }
        }

        let fixture = Fixture::new();
        // The round-one reply reports the overflowing usage, so the
        // estimate crosses MID-turn (compaction_rpc's technique); the
        // compaction summary request parks so the delivery lands inside
        // the compaction.
        let (provider, resume) = ScriptedProvider::new(vec![
            // The warmup, then the shared replies the summarizer request
            // and the post-compaction round draw (neither carries the
            // turn's ask as its trailing user message).
            ScriptedReply::text("warm answer"),
            ScriptedReply::text("mid-turn summary text"),
            ScriptedReply::text("final reply"),
        ])
        .with_chat_script(
            ASK,
            vec![ScriptedReply::tool_call_with_usage(
                "t1",
                "ls",
                json!({"path": "."}),
                overflowing_usage(),
            )],
        )
        .with_paused_reply(2);
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        warm_chat(&engine, &fixture).await;
        let task = collection(&engine)
            .create_task(seed("Search box"), b"")
            .unwrap();
        let table = engine.service.runtime.task_driver(ROOT).unwrap();
        table
            .enqueue_turn(
                &task.task_id,
                crate::orchestration::driver::TaskTurnRequest {
                    instruction: ASK.to_string(),
                    background: None,
                    params: delivery_params(&engine).await,
                },
            )
            .unwrap();
        let mut progress = table.subscribe_turns(&task.task_id).unwrap();
        // Round one ran; the mid-turn compaction request is in flight.
        crate::test_rpc::wait_for_requests(&provider, 3).await;
        let compaction_request = &provider.requests()[2];
        assert_eq!(
            compaction_request.tool_names.len(),
            0,
            "the summary request mounts no tools"
        );
        let baseline = collection(&engine).snapshot().version;
        deliver(&engine, &task.task_id, "req-1", SUPPLEMENT_1).await;
        wait_frame_version(&engine, baseline).await;

        // The compaction completes; the hook absorbs the supplement after
        // the summary, and the next request carries the compacted context
        // with the supplement appended last.
        resume.notify_one();
        crate::test_rpc::wait_for_requests(&provider, 4).await;
        wait_progress(&mut progress, 1).await;
        table.wait_idle(&task.task_id).await;
        let next_round = &provider.requests()[3];
        let summarized = crate::test_rpc::summarize(&next_round.messages);
        let seen = occurrences(&summarized, SUPPLEMENT_1);
        assert_eq!(seen.len(), 1, "absorbed exactly once: {summarized:?}");
        let summary_at = summarized
            .iter()
            .position(|text| text.contains("mid-turn summary text"))
            .expect("the compaction summary template must be in the next request");
        assert!(
            seen[0] > summary_at,
            "the supplement lands after the compaction summary: {summarized:?}"
        );

        // The History keeps the order too: the compaction summary entry,
        // then the supplement.
        let history = collection(&engine).task_history(&task.task_id).unwrap();
        let summary_index = history
            .iter()
            .position(|message| matches!(message, AgentMessage::Custom(custom) if custom.role == "compactionSummary"))
            .expect("the compaction summary entry in the task History");
        let supplement_index = history
            .iter()
            .position(|message| {
                serde_json::to_string(message)
                    .unwrap()
                    .contains(SUPPLEMENT_1)
            })
            .expect("the supplement entry in the task History");
        assert!(
            summary_index < supplement_index,
            "the supplement follows the summary in the record"
        );

        // Recorded as absorbed by the run, and the run completed.
        let settled = task_record(&engine, &task.task_id);
        assert_eq!(settled.phase, TaskPhase::Idle, "{settled:?}");
        assert_eq!(settled.unprocessed_inputs(), 0, "{settled:?}");
        assert_eq!(
            settled.inbox[0].applied_in_run, settled.run_id,
            "{settled:?}"
        );
        // The drain turn the delivery kicked skipped: absorbed at the
        // boundary already.
        assert_no_new_requests(&provider, 4).await;
    }

    /// The delivery's honest states (REQ-02): a send is deduplicated by
    /// its requestId without touching the inbox, an unknown or
    /// development-access task is refused before anything is written, and
    /// a delivered-but-resting task keeps the entry visible for the
    /// explicit continue — no run starts on its own.
    #[tokio::test]
    async fn orchestration_inbox_delivery_dedupes_refuses_and_resting_tasks_keep_the_entry() {
        let fixture = Fixture::new();
        let provider = ScriptedProvider::new(vec![
            // The warmup, then the reply the first task's drain turn falls
            // back to (its composed prompt has no chat script of its own).
            ScriptedReply::text("warm answer"),
            ScriptedReply::text("supplement handled"),
        ])
        .with_chat_script("fail ask", vec![ScriptedReply::Failed("refused".into())]);
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        warm_chat(&engine, &fixture).await;
        let task = collection(&engine)
            .create_task(seed("Search box"), b"")
            .unwrap();
        let table = engine.service.runtime.task_driver(ROOT).unwrap();

        // Unknown task: refused before any payload lands.
        let error = crate::orchestration::inbox::deliver_supplement(
            &engine.service.runtime,
            ROOT,
            "not-a-task",
            "req-0",
            "text",
            delivery_params(&engine).await,
        )
        .await
        .unwrap_err();
        assert!(error.contains("not registered"), "{error}");

        // First delivery lands; the drain turn it queued runs the
        // supplement as the task's first round and its payload document
        // stays on disk.
        let receipt = deliver(&engine, &task.task_id, "req-1", SUPPLEMENT_1).await;
        assert_eq!(receipt.input_id.matches('-').count(), 4, "engine-minted");
        let mut progress = table.subscribe_turns(&task.task_id).unwrap();
        wait_progress(&mut progress, 1).await;
        table.wait_idle(&task.task_id).await;
        let payload = collection(&engine)
            .input_payload(&task.task_id, &receipt.input_id)
            .unwrap()
            .expect("the payload document");
        assert_eq!(payload, SUPPLEMENT_1);
        assert_eq!(
            task_record(&engine, &task.task_id).unprocessed_inputs(),
            0,
            "the drain turn absorbed the supplement"
        );

        // The same requestId retried with the same payload replays the
        // original receipt: no second inbox entry, no second request.
        let replay = deliver(&engine, &task.task_id, "req-1", SUPPLEMENT_1).await;
        assert_eq!(replay.input_id, receipt.input_id);
        let after_replay = task_record(&engine, &task.task_id);
        assert_eq!(after_replay.inbox.len(), 1, "{after_replay:?}");

        // The same requestId with different content is refused.
        let error = crate::orchestration::inbox::deliver_supplement(
            &engine.service.runtime,
            ROOT,
            &task.task_id,
            "req-1",
            "different content",
            delivery_params(&engine).await,
        )
        .await
        .unwrap_err();
        assert!(error.contains("already answered"), "{error}");
        assert_eq!(
            task_record(&engine, &task.task_id).inbox.len(),
            1,
            "the conflict changed nothing"
        );

        // The delivery to a resting (failed) task keeps the entry: no run
        // starts on its own (§3.2: 已停止、未开始…不自动执行), the drain
        // turn is refused at its runnable check, and the entry stays
        // delivered for the explicit continue.
        let failing = collection(&engine)
            .create_task(seed("Failing task"), b"")
            .unwrap();
        table
            .enqueue_turn(
                &failing.task_id,
                crate::orchestration::driver::TaskTurnRequest {
                    instruction: "fail ask".to_string(),
                    background: None,
                    params: delivery_params(&engine).await,
                },
            )
            .unwrap();
        let mut failing_progress = table.subscribe_turns(&failing.task_id).unwrap();
        wait_progress(&mut failing_progress, 1).await;
        table.wait_idle(&failing.task_id).await;
        assert_eq!(
            task_record(&engine, &failing.task_id).phase,
            TaskPhase::Failed
        );
        let requests_before = provider.requests().len();
        deliver(&engine, &failing.task_id, "req-2", SUPPLEMENT_2).await;
        let resting = task_record(&engine, &failing.task_id);
        assert_eq!(resting.phase, TaskPhase::Failed, "{resting:?}");
        assert_eq!(resting.unprocessed_inputs(), 1, "{resting:?}");
        assert_no_new_requests(&provider, requests_before).await;

        // Development access is the record's business (task 21): its sends
        // are delivered like any other task's — the run's writes land
        // through the shared-write guard and wait on the permission gate.
        let mut development = seed("Development task");
        development.access = TaskAccess::Development;
        let dev_task = collection(&engine).create_task(development, b"").unwrap();
        crate::orchestration::inbox::deliver_supplement(
            &engine.service.runtime,
            ROOT,
            &dev_task.task_id,
            "req-3",
            "text",
            delivery_params(&engine).await,
        )
        .await
        .unwrap();
        assert_eq!(
            task_record(&engine, &dev_task.task_id).inbox.len(),
            1,
            "a development task's send enters its inbox"
        );
    }
}
