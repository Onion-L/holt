//! The task lifecycle the user drives (dynamic-orchestration tech design
//! §3.2, §3.3, §3.6 pt 5): the orderly stop, the explicit continue, the
//! recovery of records a restart left mid-run, and the delete fence.
//!
//! - **Stop** ([`stop_task`]): the flag lands in the record first (§3.2:
//!   停止先写取消标志), then queued work is withdrawn and the live turn's
//!   token is cancelled. Nothing runs after the flag — a result that
//!   arrives anyway settles as late — and the stop closes only once the
//!   cancelled turn's cleanup returned — the driver's `settle_turn`
//!   closes it; the caller waits for the record to leave `Stopping`).
//!   Written work is kept: a cancel never rolls files back.
//! - **Continue** ([`continue_task`]): the user's explicit reopen of a
//!   stopped, failed, interrupted, or passed task. Same record, same
//!   revision and attempt; the next run's id is minted at `BeginRun`.
//!   Unprocessed supplements ride first (the drain turn records them to
//!   the run that carries them, §3.2); without supplements a continuation
//!   prompt picks the conversation back up.
//! - **Recovery** ([`recover_on_open`], run at the collection's first
//!   open after a restart): each record left in a run-chain phase is
//!   verified against the evidence on disk, by run id. A completed reply
//!   on the History's tail is terminal evidence — the state is backfilled
//!   (`Completed`, or the stop closed). Anything unverified — a run cut
//!   mid-flight, a stop whose cleanup never finished, an in-flight review
//!   the restart lost — is marked interrupted. Queued work
//!   (waiting-for-a-slot, a queued rework) and the pending check are
//!   preserved untouched. Nothing resumes on its own: queueing a resting
//!   record is refused, and only [`continue_task`] re-enters the pipeline.
//! - **Delete fence** ([`fence_root`], called at the top of
//!   `remove_chat`): the collection refuses every write, the run table
//!   refuses new sends, queued turns are withdrawn, and each live turn's
//!   chat runtime is flagged removed under its persistence lock before
//!   its token is cancelled — a turn the cancel beats before its runtime
//!   registered refuses at its start instead of writing — so when the
//!   caller then removes the collection directory, no late callback (a
//!   winding-down turn's writes, its settle, a usage booking) can
//!   resurrect a deleted root's records (§3.6 pt 5: 先封住新动作，取消并等
//!   所有相关操作结束，再清理).

use std::time::Duration;

use holt_core::agent::types::AgentMessage;
use holt_core::ai::types::StopReason;
use holt_proto::{ChatTask, TaskOutcome, TaskPhase};

use std::sync::Arc;

use crate::agent::AgentRuntime;
use crate::orchestration::driver::TaskTurnRequest;
use crate::orchestration::model::TaskAction;
use crate::orchestration::runtime::TaskRunParams;
use crate::orchestration::store::TaskCollection;

/// How long a stop waits for the cancelled turn's cleanup to return
/// before reporting the wait honestly (the record remains `Stopping`; the
/// caller can look again). Tool cleanup is bounded by the run loop's own
/// unwind, so this is a backstop, not the mechanism.
const STOP_SETTLE_TIMEOUT: Duration = Duration::from_secs(10);

/// The recovery wait's poll interval — the record's phase is the
/// observable; no fixed delay stands in for it.
const STOP_POLL: Duration = Duration::from_millis(10);

/// Stop one task (§3.2): the flag lands first, then the cancel goes out,
/// and the returned record shows the closed stop. Idempotent at the rest
/// states — stopping an already stopped, failed, interrupted, passed, or
/// idle task is a no-op that returns the record unchanged.
pub(crate) async fn stop_task(
    runtime: &Arc<AgentRuntime>,
    root_chat_id: &str,
    task_id: &str,
) -> Result<ChatTask, String> {
    let collection = runtime
        .task_collection(root_chat_id)
        .map_err(|error| error.to_string())?;
    let task = record(&collection, task_id)?;
    if task.phase.is_at_rest() {
        // Nothing is running and nothing is queued — the record already
        // says so. A second stop changes nothing.
        return Ok(task);
    }
    if task.phase != TaskPhase::Stopping {
        // The cancel flag goes down before anything is cancelled (§3.2):
        // from here on, no result can settle and no input can be absorbed.
        collection
            .apply_task_action(task_id, TaskAction::RequestStop)
            .map_err(|error| error.to_string())?;
    }
    // Withdraw the queued work, then cancel the live turn — the order the
    // design names: flag, then cancel.
    let table = runtime
        .task_driver(root_chat_id)
        .map_err(|error| error.to_string())?;
    table.cancel_wait(task_id);
    super::review::cancel_review(runtime, task_id);
    let live = table.interrupt_turn(task_id);
    // A question the task left open retires with the stop (task 21): an
    // answer arriving afterwards finds nothing parked on it.
    super::gates::retire_questions(runtime, root_chat_id, task_id);
    // A conflict one of the task's writes was refused into retires with
    // the stop (task 22): a ruling arriving afterwards applies to nothing,
    // and the change is judged afresh when the task continues.
    if let Some(ledger) = runtime.cached_conflict_ledger(root_chat_id) {
        ledger.retire_task(task_id);
    }
    if !live {
        // Nothing was in flight: the stop's cleanup is the trivially empty
        // gap after the flag, and it closes now. A driver racing between
        // the flag and here may have closed it already — tolerated below.
        return settle_stop(&collection, task_id);
    }
    // Cleanup is running: the driver's settle closes the stop when the
    // cancelled turn returns. The record leaving `Stopping` is the
    // observable.
    wait_stop_settled(runtime, root_chat_id, task_id).await
}

/// Close a stop whose cleanup already finished: `Stopping` settles into
/// `Stopped`, keeping written work and the run's own recorded outcome
/// (the state machine's stop settlement never overwrites one). A record
/// that left `Stopping` meanwhile — a racing driver closed it — returns
/// as it stands.
fn settle_stop(collection: &TaskCollection, task_id: &str) -> Result<ChatTask, String> {
    let task = record(collection, task_id)?;
    if task.phase != TaskPhase::Stopping {
        return Ok(task);
    }
    collection
        .apply_task_action(
            task_id,
            TaskAction::SettleRun {
                outcome: TaskOutcome::Stopped {
                    run_id: task.run_id.clone(),
                },
            },
        )
        .map_err(|error| error.to_string())
}

/// Wait for the cancelled turn's cleanup to return and the driver's
/// settle to close the stop. A root deleted while the stop settles ends
/// the wait with the honest report instead of spinning.
async fn wait_stop_settled(
    runtime: &AgentRuntime,
    root_chat_id: &str,
    task_id: &str,
) -> Result<ChatTask, String> {
    let deadline = std::time::Instant::now() + STOP_SETTLE_TIMEOUT;
    loop {
        if runtime.live_chat(root_chat_id).is_none() {
            return Err(format!(
                "root chat {root_chat_id} was deleted while task {task_id}'s stop was settling"
            ));
        }
        let collection = runtime
            .task_collection(root_chat_id)
            .map_err(|error| error.to_string())?;
        let task = record(&collection, task_id)?;
        if task.phase != TaskPhase::Stopping {
            return Ok(task);
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "task {task_id}'s stop did not finish within {STOP_SETTLE_TIMEOUT:?}; it remains \
                 stopping until the cancelled turn's cleanup returns"
            ));
        }
        tokio::time::sleep(STOP_POLL).await;
    }
}

/// Continue one task — the user's explicit reopen of a stopped, failed,
/// interrupted, or passed task (§3.2: 沿用原记录，分配新 runId). The same
/// record keeps its revision and attempt; the next run's id is minted at
/// `BeginRun`. Unprocessed supplements ride first, through the drain
/// turn that records them to the run carrying them; without them a
/// continuation prompt picks the conversation back up. The turn runs when
/// the driver admits it — the returned record shows it queued.
pub(crate) async fn continue_task(
    runtime: &Arc<AgentRuntime>,
    root_chat_id: &str,
    task_id: &str,
    params: TaskRunParams,
) -> Result<ChatTask, String> {
    let collection = runtime
        .task_collection(root_chat_id)
        .map_err(|error| error.to_string())?;
    let task = record(&collection, task_id)?;
    let user_wait = task.phase == TaskPhase::Waiting
        && matches!(task.waiting_for, Some(holt_proto::TaskWaitReason::User));
    if !matches!(
        task.phase,
        TaskPhase::Stopped | TaskPhase::Failed | TaskPhase::Interrupted | TaskPhase::Passed
    ) && !user_wait
    {
        return Err(format!(
            "task {task_id} is {:?}; continue reopens a stopped, failed, interrupted, passed, or \
             user-waiting task",
            task.phase
        ));
    }
    // The explicit continue: same record, waiting for a slot again.
    let task = collection
        .apply_task_action(task_id, TaskAction::Continue)
        .map_err(|error| error.to_string())?;
    let table = runtime
        .task_driver(root_chat_id)
        .map_err(|error| error.to_string())?;
    if task.unprocessed_inputs() > 0 {
        // The supplements are the work the reopen owes: the drain turn
        // carries every unprocessed text and records them to the new run
        // before it starts (§3.2: 启动前先落盘 runId 和本轮输入).
        table
            .enqueue_inbox_turn(task_id, params)
            .map_err(|error| error.to_string())?;
    } else {
        table
            .enqueue_turn(
                task_id,
                TaskTurnRequest {
                    instruction: continuation_instruction(),
                    background: None,
                    params,
                },
            )
            .map_err(|error| error.to_string())?;
    }
    Ok(task)
}

/// The continuation prompt: the conversation's own record (the task's
/// History) carries what happened; the prompt only reopens it.
fn continuation_instruction() -> String {
    "The user reopened this task after its previous run ended. Continue from where the \
     conversation left off: resolve anything the last run left unfinished, and carry the \
     objective forward."
        .to_string()
}

/// Recover a collection opened after a restart (§3.2: 重启时用 runId 核对
/// 已完成的结果): every record left in a run-chain phase is checked
/// against the evidence on disk and settled honestly; queued work and the
/// pending check stand untouched. Runs at the collection's first open —
/// before any driver, delivery, or watch can act on a stale phase — and
/// is idempotent (nothing it leaves behind is in its input set).
pub(crate) fn recover_on_open(collection: &TaskCollection) {
    for task in collection.snapshot().tasks {
        let Some(action) = recovery_action(collection, &task) else {
            continue;
        };
        match collection.apply_task_action(&task.task_id, action) {
            Ok(recovered) => tracing::info!(
                target: "holt::orchestration",
                task_id = %task.task_id,
                from = ?task.phase,
                to = ?recovered.phase,
                "recovered a task record a restart left mid-run"
            ),
            Err(error) => tracing::warn!(
                target: "holt::orchestration",
                task_id = %task.task_id,
                %error,
                "a task record a restart left mid-run could not be recovered"
            ),
        }
    }
}

/// The recovery decision for one record: `None` for every phase a
/// restart may honestly leave standing (idle, waiting, rework-queued,
/// pending check, and the rest states), an action for the phases a dead
/// process leaves behind.
fn recovery_action(collection: &TaskCollection, task: &ChatTask) -> Option<TaskAction> {
    match task.phase {
        TaskPhase::Running => {
            let Some(run_id) = task.run_id.clone() else {
                // BeginRun always records the run; a Running record
                // without one names no run to verify — unverified.
                return Some(TaskAction::MarkInterrupted);
            };
            Some(if run_left_terminal_evidence(collection, task) {
                // The reply landed before the settle was lost: the run's
                // terminal state is on disk — only the status is
                // backfilled. Unprocessed supplements route the record
                // back through the inbox; nothing runs.
                TaskAction::SettleRun {
                    outcome: TaskOutcome::Completed { run_id },
                }
            } else {
                TaskAction::MarkInterrupted
            })
        }
        TaskPhase::Stopping => {
            Some(if run_left_terminal_evidence(collection, task) {
                // The turn finished before the stop's settlement was
                // lost — the cleanup is done, the stop closes. The
                // settlement keeps the run's own recorded outcome.
                TaskAction::SettleRun {
                    outcome: TaskOutcome::Stopped {
                        run_id: task.run_id.clone(),
                    },
                }
            } else {
                // The cancel flag is down but the cleanup never finished:
                // no terminal evidence, so the honest mark is interrupted,
                // never the cleanup-completed stopped settlement.
                TaskAction::MarkInterrupted
            })
        }
        // An in-flight review lives only in memory; the restart lost it.
        // A record claiming a review nobody will drive deadlocks the
        // machine (continue needs a rest state), so the honest mark is
        // interrupted (§3.2: 缺终态的审核标「已中断」). The pending check —
        // the work finished, only the check owed — is preserved above.
        TaskPhase::Reviewing => Some(TaskAction::MarkInterrupted),
        // An approval lives only in the process's registry (task 21): a
        // restart kept none, so a run parked on one can never resume — the
        // honest mark is interrupted. A question wait survives a restart:
        // its card is in the task's own documents.
        TaskPhase::Waiting
            if matches!(task.waiting_for, Some(holt_proto::TaskWaitReason::Approval)) =>
        {
            Some(TaskAction::MarkInterrupted)
        }
        _ => None,
    }
}

/// Whether the record's current run left terminal evidence on disk: the
/// History's tail is a completed reply (the run loop appends it when the
/// model finished, before the settle commits). Any other tail — an ask
/// with no reply, a tool round awaiting its next request, an aborted or
/// errored stream — proves nothing about completion.
fn run_left_terminal_evidence(collection: &TaskCollection, task: &ChatTask) -> bool {
    match collection.task_history(&task.task_id) {
        Ok(history) => matches!(
            history.last(),
            Some(AgentMessage::Assistant(assistant))
                if assistant.stop_reason == StopReason::Stop
        ),
        Err(error) => {
            // An unreadable History is a storage failure on the recovery
            // path: surfaced here, and treated as unverified — an
            // interrupted record never fabricates a completion.
            tracing::warn!(
                target: "holt::orchestration",
                task_id = %task.task_id,
                %error,
                "the task's History could not be read for recovery; the run is treated as \
                 unverified"
            );
            false
        }
    }
}

/// Fence a root chat's orchestration state for deletion (§3.6 pt 5) —
/// called at the top of `remove_chat`, before any record is removed: the
/// collection refuses every write (from any Arc held), the run table
/// refuses new sends and withdraws queued turns, and each live turn is
/// neutralized — its chat runtime flagged removed under the persistence
/// lock, then its token cancelled. After this returns, nothing a late
/// callback writes can recreate the task documents, and the caller can
/// remove the directory.
pub(crate) fn fence_root(runtime: &AgentRuntime, root_chat_id: &str) {
    if let Some(collection) = runtime.cached_task_collection(root_chat_id) {
        collection.fence();
    }
    super::review::cancel_root_reviews(runtime, root_chat_id);
    if let Some(table) = runtime.cached_task_driver(root_chat_id) {
        table.fence_for_delete();
    }
}

/// Stop every task run the runtime owns — the application-quit path. New
/// sends are refused, queued turns are withdrawn, and the live turns'
/// tokens are cancelled, so the drivers stop promptly. The records are
/// deliberately not fenced and the documents not touched: quitting is not
/// deleting — whatever a cancelled turn left behind is what the next
/// start's recovery verifies.
pub(crate) fn stop_task_runs(runtime: &AgentRuntime) {
    super::review::cancel_all_reviews(runtime);
    for table in runtime.task_driver_tables() {
        table.stop_all();
    }
}

/// One task's record out of a collection.
fn record(collection: &TaskCollection, task_id: &str) -> Result<ChatTask, String> {
    collection
        .snapshot()
        .tasks
        .into_iter()
        .find(|task| task.task_id == task_id)
        .ok_or_else(|| format!("task {task_id} is not registered in this collection"))
}

#[cfg(test)]
mod tests {
    use super::continuation_instruction;

    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::json;
    use tokio::sync::Notify;

    use crate::test_rpc::{Fixture, ScriptedProvider, ScriptedReply};
    use holt_core::agent::types::AgentMessage;
    use holt_core::ai::types::{
        AssistantContent, AssistantMessage, RoleUser, StopReason, TextContent, UserContent,
        UserMessage,
    };
    use holt_proto::{TaskAccess, TaskCreator, TaskPhase, TaskSeed, TaskSource, TaskWaitReason};
    use holt_rpc::{RpcReply, RpcService as _, methods};

    use crate::orchestration::driver::TaskRunTable;
    use crate::orchestration::model::{TaskAction, TransitionError};
    use crate::orchestration::runtime::TaskRunParams;
    use crate::orchestration::store::TaskCollection;

    const ROOT: &str = "chat-1";
    /// How long "nothing arrives" waits before passing (the terminal-event
    /// module's shape): the bounded absence window.
    const NO_EVENT: Duration = Duration::from_millis(300);
    const WAIT: Duration = Duration::from_secs(10);
    const WARMUP: &str = "warm the chat cwd";
    const ASK: &str = "Where is the search box placement decided?";
    const SUPPLEMENT: &str = "Also cover the pinyin input variant, please.";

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

    fn managed_seed(title: &str) -> TaskSeed {
        TaskSeed {
            managed: true,
            created_by: TaskCreator::MainAgent,
            ..seed(title)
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

    async fn create_task(engine: &crate::LocalEngine, title: &str) -> holt_proto::ChatTask {
        collection(engine).create_task(seed(title), b"").unwrap()
    }

    fn user_message(text: &str, timestamp: i64) -> AgentMessage {
        AgentMessage::User(UserMessage {
            role: RoleUser,
            timestamp,
            content: UserContent::Text(text.to_string()),
        })
    }

    /// The completed reply the recovery reads as terminal evidence — the
    /// shape the run loop appends when the model finished.
    fn assistant_stop(text: &str, timestamp: i64) -> AgentMessage {
        AgentMessage::Assistant(Box::new(AssistantMessage {
            content: vec![AssistantContent::Text(TextContent {
                text: text.to_string(),
                ..Default::default()
            })],
            timestamp,
            stop_reason: StopReason::Stop,
            ..Default::default()
        }))
    }

    /// The resolved model pieces a turn send carries — the shape the RPC
    /// slice resolves at send time.
    async fn turn_params(engine: &crate::LocalEngine) -> TaskRunParams {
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

    /// One ordinary Turn parks the project directory on the root chat —
    /// the cwd a task turn follows. The Turn's terminal event is the
    /// settle signal.
    async fn warm_chat(engine: &crate::LocalEngine, fixture: &Fixture) {
        let RpcReply::Stream(mut events) = engine
            .handle(methods::WATCH_TURN_TERMINAL_EVENTS, json!({}))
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

    /// AC-1, the mid-run window: the engine quits while a task turn is
    /// parked mid-run with a supplement delivered behind it. The app
    /// shutdown stops the run (no request joins afterwards), the restart
    /// runs nothing, and the first touch of the collection recovers the
    /// record as interrupted with the supplement still unprocessed.
    #[tokio::test]
    async fn orchestration_lifecycle_an_exit_mid_run_recovers_as_interrupted_and_runs_nothing() {
        let fixture = Fixture::new();
        let provider = ScriptedProvider::new(vec![ScriptedReply::text("warm answer")])
            .with_chat_script(
                ASK,
                vec![
                    ScriptedReply::tool_call("t1", "ls", json!({"path": "."})),
                    ScriptedReply::text("never reached"),
                ],
            );
        let (provider, _pause) = provider.with_paused_reply(2);
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        warm_chat(&engine, &fixture).await;
        let task = create_task(&engine, "Mid-run exit").await;
        let table = engine.service.runtime.task_driver(ROOT).unwrap();
        table
            .enqueue_turn(
                &task.task_id,
                crate::orchestration::driver::TaskTurnRequest {
                    instruction: ASK.to_string(),
                    background: None,
                    params: turn_params(&engine).await,
                },
            )
            .unwrap();
        // The turn made its tool round and parked on the paused second
        // request: the tool executed, no terminal result exists.
        crate::test_rpc::wait_for_requests(&provider, 3).await;
        // A supplement delivered mid-run: no absorb boundary reaches it,
        // and its drain turn queues behind the running one.
        crate::orchestration::inbox::deliver_supplement(
            &engine.service.runtime,
            ROOT,
            &task.task_id,
            "req-1",
            SUPPLEMENT,
            turn_params(&engine).await,
        )
        .await
        .unwrap();

        // The app quits. The shutdown stops the task run: the driver is
        // aborted with the turn parked, the record still says Running.
        drop(engine);
        assert_no_new_requests(&provider, 3).await;

        // The restart: nothing resumes on its own.
        let engine = fixture.engine(&provider);
        assert_no_new_requests(&provider, 3).await;
        // The first touch of the collection verifies the mid-run record
        // against the disk and marks it interrupted — by the run it left
        // behind — with the supplement still unprocessed.
        let record = task_record(&engine, &task.task_id);
        assert_eq!(record.phase, TaskPhase::Interrupted, "{record:?}");
        let run_id = record
            .run_id
            .clone()
            .expect("the interrupted run stays recorded");
        assert!(!run_id.is_empty(), "{record:?}");
        assert_eq!(record.unprocessed_inputs(), 1, "{record:?}");
        assert_eq!(record.inbox[0].state, holt_proto::TaskInputState::Delivered);
        assert_eq!(
            record.inbox[0].applied_in_run, None,
            "the cancelled run must not be credited with the supplement: {record:?}"
        );
        // And nothing ran for it: the request count still stands.
        assert_no_new_requests(&provider, 3).await;
    }

    /// AC-1, the result-written window: the reply landed in the task's
    /// History but the settle never committed. The restart verifies by
    /// run id, backfills the terminal state, and routes the record back
    /// through the inbox for the unprocessed supplement — without a
    /// single model request.
    #[tokio::test]
    async fn orchestration_lifecycle_an_exit_after_the_result_landed_backfills_the_terminal_state()
    {
        let fixture = Fixture::new();
        let provider = ScriptedProvider::new(vec![]);
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        let collection = collection(&engine);
        let task = collection.create_task(seed("Backfill"), b"").unwrap();
        let run = uuid::Uuid::new_v4().to_string();
        collection
            .apply_task_action(
                &task.task_id,
                TaskAction::BeginRun {
                    run_id: run.clone(),
                },
            )
            .unwrap();
        // The turn's documents landed; the settle is what the exit cut
        // off.
        collection
            .append_task_history(&task.task_id, &user_message("the ask", 1))
            .unwrap();
        collection
            .append_task_history(&task.task_id, &assistant_stop("the finished reply", 2))
            .unwrap();
        // A supplement delivered before the exit stays unprocessed.
        collection
            .deliver_input("req-1", &task.task_id, "input-1", SUPPLEMENT)
            .unwrap();
        assert_eq!(
            task_record(&engine, &task.task_id).phase,
            TaskPhase::Running
        );

        drop(engine);
        let engine = fixture.engine(&provider);
        assert_no_new_requests(&provider, 0).await;

        // The first touch verifies by run id and backfills: completed,
        // routed back through the inbox for the supplement, nothing run.
        let record = task_record(&engine, &task.task_id);
        assert_eq!(record.phase, TaskPhase::Waiting, "{record:?}");
        assert_eq!(record.waiting_for, Some(TaskWaitReason::Slot), "{record:?}");
        assert_eq!(
            record.outcome,
            Some(holt_proto::TaskOutcome::Completed {
                run_id: run.clone()
            }),
            "{record:?}"
        );
        assert_eq!(record.unprocessed_inputs(), 1, "{record:?}");
        assert_no_new_requests(&provider, 0).await;
    }

    /// The recovery matrix: a run with terminal evidence is backfilled; a
    /// run without one, a stop whose cleanup never finished, and an
    /// in-flight review the restart lost are marked interrupted; the
    /// queued slot wait and the pending check stand untouched. Queueing a
    /// resting record is refused — only the explicit continue re-enters.
    #[tokio::test]
    async fn orchestration_lifecycle_recovery_backfills_only_verified_terms_and_preserves_the_rest()
    {
        let fixture = Fixture::new();
        let provider = ScriptedProvider::new(vec![]);
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        let store = collection(&engine);

        // A run whose reply landed: backfilled completed.
        let evidenced = store.create_task(seed("Evidenced"), b"").unwrap();
        let evidenced_run = uuid::Uuid::new_v4().to_string();
        store
            .apply_task_action(
                &evidenced.task_id,
                TaskAction::BeginRun {
                    run_id: evidenced_run.clone(),
                },
            )
            .unwrap();
        store
            .append_task_history(&evidenced.task_id, &user_message("the ask", 1))
            .unwrap();
        store
            .append_task_history(&evidenced.task_id, &assistant_stop("done", 2))
            .unwrap();

        // A run cut before any reply: interrupted.
        let blind = store.create_task(seed("Blind"), b"").unwrap();
        store
            .apply_task_action(
                &blind.task_id,
                TaskAction::BeginRun {
                    run_id: uuid::Uuid::new_v4().to_string(),
                },
            )
            .unwrap();

        // A stop whose cleanup was cut off: interrupted, never the
        // cleanup-completed stopped settlement.
        let stopping = store.create_task(seed("Stopping"), b"").unwrap();
        store
            .apply_task_action(
                &stopping.task_id,
                TaskAction::BeginRun {
                    run_id: uuid::Uuid::new_v4().to_string(),
                },
            )
            .unwrap();
        store
            .apply_task_action(&stopping.task_id, TaskAction::RequestStop)
            .unwrap();

        // A review in flight is lost with the process: interrupted. The
        // pending check it raced is preserved.
        let checking = store.create_task(managed_seed("Checking"), b"").unwrap();
        let check_run = uuid::Uuid::new_v4().to_string();
        store
            .apply_task_action(&checking.task_id, TaskAction::Queue)
            .unwrap();
        store
            .apply_task_action(
                &checking.task_id,
                TaskAction::BeginRun {
                    run_id: check_run.clone(),
                },
            )
            .unwrap();
        store
            .apply_task_action(
                &checking.task_id,
                TaskAction::SettleRun {
                    outcome: holt_proto::TaskOutcome::Completed {
                        run_id: check_run.clone(),
                    },
                },
            )
            .unwrap();
        assert_eq!(
            task_record(&engine, &checking.task_id).phase,
            TaskPhase::PendingCheck
        );
        // A queued slot wait is preserved as-is.
        let queued = store.create_task(seed("Queued"), b"").unwrap();
        store
            .apply_task_action(&queued.task_id, TaskAction::Queue)
            .unwrap();

        drop(engine);
        let engine = fixture.engine(&provider);
        assert_no_new_requests(&provider, 0).await;
        // One touch recovers the whole collection.
        let _ = task_record(&engine, &evidenced.task_id);

        let evidenced_now = task_record(&engine, &evidenced.task_id);
        assert_eq!(evidenced_now.phase, TaskPhase::Idle, "{evidenced_now:?}");
        assert_eq!(
            evidenced_now.outcome,
            Some(holt_proto::TaskOutcome::Completed {
                run_id: evidenced_run,
            }),
            "{evidenced_now:?}"
        );
        assert_eq!(
            task_record(&engine, &blind.task_id).phase,
            TaskPhase::Interrupted
        );
        assert_eq!(
            task_record(&engine, &stopping.task_id).phase,
            TaskPhase::Interrupted,
            "a stop without finished cleanup is interrupted, never stopped"
        );
        // The pending check survived; the in-flight review did not.
        assert_eq!(
            task_record(&engine, &checking.task_id).phase,
            TaskPhase::PendingCheck,
            "the pending check is preserved"
        );
        assert_eq!(
            task_record(&engine, &queued.task_id).phase,
            TaskPhase::Waiting,
            "the queued slot wait is preserved"
        );
        assert_eq!(
            task_record(&engine, &queued.task_id).waiting_for,
            Some(TaskWaitReason::Slot)
        );

        // Nothing resumes on its own: queueing an interrupted record is
        // refused, and the recovery is idempotent — a second open moves
        // nothing.
        let reopened = collection(&engine);
        let error = reopened
            .apply_task_action(&blind.task_id, TaskAction::Queue)
            .unwrap_err();
        assert!(
            matches!(
                error,
                crate::orchestration::store::StoreError::Transition(
                    TransitionError::InvalidPhase { .. }
                )
            ),
            "{error:?}"
        );
        let before = reopened.snapshot();
        crate::orchestration::lifecycle::recover_on_open(&reopened);
        assert_eq!(reopened.snapshot(), before, "recovery must be idempotent");
        assert_no_new_requests(&provider, 0).await;
    }

    /// AC-02, target-only half: stopping a task lands the flag, cancels
    /// its turn, and settles the stop — while another task's turn keeps
    /// running to its own completion. The cancelled task keeps everything
    /// it wrote (no rollback), and a further stop is a no-op.
    #[tokio::test]
    async fn orchestration_lifecycle_a_stop_cancels_only_its_task_and_keeps_the_written_work() {
        let fixture = Fixture::new();
        let observed = Arc::new(Notify::new());
        let finish = Arc::new(Notify::new());
        let gate_b = Arc::new(Notify::new());
        let provider = ScriptedProvider::new(vec![ScriptedReply::text("warm answer")])
            .with_chat_script(
                ASK,
                vec![ScriptedReply::Cancelling {
                    observed: observed.clone(),
                    finish: finish.clone(),
                }],
            )
            .with_chat_script(
                "the neighbor's ask",
                vec![ScriptedReply::gated(gate_b.clone(), "neighbor answer")],
            );
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        warm_chat(&engine, &fixture).await;
        let stopping = create_task(&engine, "Stopping task").await;
        let neighbor = create_task(&engine, "Neighbor task").await;
        let table = engine.service.runtime.task_driver(ROOT).unwrap();
        for (task, ask) in [(&stopping, ASK), (&neighbor, "the neighbor's ask")] {
            table
                .enqueue_turn(
                    &task.task_id,
                    crate::orchestration::driver::TaskTurnRequest {
                        instruction: ask.to_string(),
                        background: None,
                        params: turn_params(&engine).await,
                    },
                )
                .unwrap();
        }
        crate::test_rpc::wait_for_requests(&provider, 3).await;
        let history_before = collection(&engine).task_history(&stopping.task_id).unwrap();
        let run_id = task_record(&engine, &stopping.task_id)
            .run_id
            .clone()
            .expect("the live run is recorded");

        // The stop: the returned record shows the closed stop. The
        // settlement names the run it closed and clears the task's live
        // run (the state machine's stop settlement).
        let stopped = crate::orchestration::lifecycle::stop_task(
            &engine.service.runtime,
            ROOT,
            &stopping.task_id,
        )
        .await
        .unwrap();
        assert_eq!(stopped.phase, TaskPhase::Stopped, "{stopped:?}");
        assert_eq!(
            stopped.outcome,
            Some(holt_proto::TaskOutcome::Stopped {
                run_id: Some(run_id.clone()),
            }),
            "{stopped:?}"
        );
        assert_eq!(stopped.run_id, None, "{stopped:?}");
        // No new request joined: the cancelled turn's next round never ran.
        assert_no_new_requests(&provider, 3).await;

        // The cancel rolled nothing back: everything the turn wrote
        // before the stop is still in its History.
        let history_after = collection(&engine).task_history(&stopping.task_id).unwrap();
        assert!(
            history_after.len() >= history_before.len(),
            "the stop must not roll the History back: {history_before:?} -> {history_after:?}"
        );
        assert!(
            history_after.iter().any(|message| {
                matches!(message, AgentMessage::User(user) if matches!(&user.content, UserContent::Text(text) if text == ASK))
            }),
            "the turn's written entry vanished: {history_after:?}"
        );

        // A second stop is a no-op at the rest state.
        let again = crate::orchestration::lifecycle::stop_task(
            &engine.service.runtime,
            ROOT,
            &stopping.task_id,
        )
        .await
        .unwrap();
        assert_eq!(again.phase, TaskPhase::Stopped, "{again:?}");

        // The neighbor was never touched: still running until its own
        // gate releases, then it completes.
        assert_eq!(
            task_record(&engine, &neighbor.task_id).phase,
            TaskPhase::Running,
            "the stop leaked onto the neighbor task"
        );
        gate_b.notify_one();
        let mut progress = table.subscribe_turns(&neighbor.task_id).unwrap();
        wait_progress(&mut progress, 1).await;
        let neighbor_done = task_record(&engine, &neighbor.task_id);
        assert_eq!(neighbor_done.phase, TaskPhase::Idle, "{neighbor_done:?}");
        assert!(
            matches!(
                neighbor_done.outcome,
                Some(holt_proto::TaskOutcome::Completed { .. })
            ),
            "{neighbor_done:?}"
        );
    }

    /// AC-09's engine half: a stopped task stays stopped against a late
    /// result and never reruns on its own; the user's explicit continue
    /// reopens it with its unprocessed supplements riding the new run.
    #[tokio::test]
    async fn orchestration_lifecycle_a_stopped_task_stays_stopped_until_continue_reopens_it() {
        let fixture = Fixture::new();
        let observed = Arc::new(Notify::new());
        let finish = Arc::new(Notify::new());
        // The reopened run's reply rides the shared script: the drain
        // turn's prompt is composed at pop time, so no chat script can
        // key on it (the inbox slice's shape).
        let provider = ScriptedProvider::new(vec![
            ScriptedReply::text("warm answer"),
            ScriptedReply::text("supplement handled"),
        ])
        .with_chat_script(
            ASK,
            vec![ScriptedReply::Cancelling {
                observed: observed.clone(),
                finish: finish.clone(),
            }],
        );
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        warm_chat(&engine, &fixture).await;
        let task = create_task(&engine, "Stopped task").await;
        let table = engine.service.runtime.task_driver(ROOT).unwrap();
        table
            .enqueue_turn(
                &task.task_id,
                crate::orchestration::driver::TaskTurnRequest {
                    instruction: ASK.to_string(),
                    background: None,
                    params: turn_params(&engine).await,
                },
            )
            .unwrap();
        crate::test_rpc::wait_for_requests(&provider, 2).await;
        let run_id = task_record(&engine, &task.task_id)
            .run_id
            .clone()
            .expect("the live run is recorded");
        // A supplement arrives mid-run; its drain turn queues behind.
        crate::orchestration::inbox::deliver_supplement(
            &engine.service.runtime,
            ROOT,
            &task.task_id,
            "req-1",
            SUPPLEMENT,
            turn_params(&engine).await,
        )
        .await
        .unwrap();

        let stopped = crate::orchestration::lifecycle::stop_task(
            &engine.service.runtime,
            ROOT,
            &task.task_id,
        )
        .await
        .unwrap();
        assert_eq!(stopped.phase, TaskPhase::Stopped, "{stopped:?}");
        // The drain turn the delivery queued was withdrawn with the stop:
        // no request joined, the supplement stays unprocessed.
        assert_no_new_requests(&provider, 2).await;
        let record = task_record(&engine, &task.task_id);
        assert_eq!(record.unprocessed_inputs(), 1, "{record:?}");

        // A late result naming the stopped run cannot revive it: the
        // stop's flag refuses the settlement outright.
        let error = collection(&engine)
            .apply_task_action(
                &task.task_id,
                TaskAction::SettleRun {
                    outcome: holt_proto::TaskOutcome::Completed {
                        run_id: run_id.clone(),
                    },
                },
            )
            .unwrap_err();
        assert!(
            matches!(
                error,
                crate::orchestration::store::StoreError::Transition(
                    TransitionError::LateResult { .. }
                )
            ),
            "{error:?}"
        );
        assert_eq!(
            task_record(&engine, &task.task_id).phase,
            TaskPhase::Stopped,
        );
        // And a plain queue is refused too: only the explicit continue.
        let error = collection(&engine)
            .apply_task_action(&task.task_id, TaskAction::Queue)
            .unwrap_err();
        assert!(matches!(
            error,
            crate::orchestration::store::StoreError::Transition(
                TransitionError::InvalidPhase { .. }
            )
        ));

        // The continue: the supplements ride the reopened run — the drain
        // turn carries the text and records it to the new run before it
        // starts.
        let reopened = crate::orchestration::lifecycle::continue_task(
            &engine.service.runtime,
            ROOT,
            &task.task_id,
            turn_params(&engine).await,
        )
        .await
        .unwrap();
        assert_eq!(reopened.phase, TaskPhase::Waiting, "{reopened:?}");
        let mut progress = table.subscribe_turns(&task.task_id).unwrap();
        wait_progress(&mut progress, 2).await;
        crate::test_rpc::wait_for_requests(&provider, 3).await;
        let drained = &provider.requests()[2];
        let summarized = crate::test_rpc::summarize(&drained.messages);
        assert!(
            summarized
                .iter()
                .any(|message| message.contains(SUPPLEMENT)),
            "the reopened run lost the supplement: {summarized:?}"
        );
        let settled = task_record(&engine, &task.task_id);
        assert_eq!(settled.phase, TaskPhase::Idle, "{settled:?}");
        assert_eq!(settled.unprocessed_inputs(), 0, "{settled:?}");
        assert_eq!(
            settled.inbox[0].state,
            holt_proto::TaskInputState::Processed,
            "{settled:?}"
        );
        let new_run = settled.inbox[0]
            .applied_in_run
            .clone()
            .expect("the supplement is recorded to the reopened run");
        assert_ne!(new_run, run_id, "the reopened run must be a fresh run id");
        assert_eq!(
            settled.outcome,
            Some(holt_proto::TaskOutcome::Completed { run_id: new_run }),
            "{settled:?}"
        );
    }

    /// The continuation prompt is the reopen's own path when nothing is
    /// pending: a failed task continues on the same record with a fresh
    /// run, and continuing an idle task is refused.
    #[tokio::test]
    async fn orchestration_lifecycle_a_continue_without_supplements_sends_the_continuation_prompt()
    {
        let fixture = Fixture::new();
        let provider = ScriptedProvider::new(vec![ScriptedReply::text("warm answer")])
            .with_chat_script(
                "fail ask",
                vec![ScriptedReply::Failed("the provider refused".into())],
            )
            .with_chat_script(
                continuation_instruction().as_str(),
                vec![ScriptedReply::text("picked back up")],
            );
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        warm_chat(&engine, &fixture).await;
        let failing = create_task(&engine, "Failed task").await;
        let untouched = create_task(&engine, "Untouched task").await;
        let table = engine.service.runtime.task_driver(ROOT).unwrap();
        table
            .enqueue_turn(
                &failing.task_id,
                crate::orchestration::driver::TaskTurnRequest {
                    instruction: "fail ask".to_string(),
                    background: None,
                    params: turn_params(&engine).await,
                },
            )
            .unwrap();
        let mut progress = table.subscribe_turns(&failing.task_id).unwrap();
        wait_progress(&mut progress, 1).await;
        let failed = task_record(&engine, &failing.task_id);
        assert_eq!(failed.phase, TaskPhase::Failed, "{failed:?}");

        // Continuing an idle task is refused — nothing to reopen.
        let error = crate::orchestration::lifecycle::continue_task(
            &engine.service.runtime,
            ROOT,
            &untouched.task_id,
            turn_params(&engine).await,
        )
        .await
        .unwrap_err();
        assert!(error.contains("continue reopens"), "{error}");

        // The failed task reopens on the same record with a fresh run.
        let reopened = crate::orchestration::lifecycle::continue_task(
            &engine.service.runtime,
            ROOT,
            &failing.task_id,
            turn_params(&engine).await,
        )
        .await
        .unwrap();
        assert_eq!(reopened.phase, TaskPhase::Waiting, "{reopened:?}");
        assert_eq!(
            reopened.outcome, failed.outcome,
            "the continue keeps the recorded failure until the new run supersedes it"
        );
        wait_progress(&mut progress, 2).await;
        crate::test_rpc::wait_for_requests(&provider, 3).await;
        let continued = &provider.requests()[2];
        let summarized = crate::test_rpc::summarize(&continued.messages);
        assert!(
            summarized
                .iter()
                .any(|message| message.contains(continuation_instruction().as_str())),
            "the continuation prompt missing from the reopened run: {summarized:?}"
        );
        let settled = task_record(&engine, &failing.task_id);
        assert_eq!(settled.phase, TaskPhase::Idle, "{settled:?}");
        assert_eq!(settled.attempt, failed.attempt, "{settled:?}");
        assert_eq!(settled.revision, failed.revision, "{settled:?}");
    }

    /// AC-02, resurrection half: deleting the root chat mid-run fences
    /// the task state, cancels the live turn, and removes the records —
    /// and the late callback (the cancelled turn winding down, its
    /// settle, its usage) resurrects nothing: no collection directory, no
    /// ledger, no write through a held Arc.
    #[tokio::test]
    async fn orchestration_lifecycle_a_deleted_root_stays_deleted_against_late_callbacks() {
        let fixture = Fixture::new();
        let observed = Arc::new(Notify::new());
        let finish = Arc::new(Notify::new());
        let provider = ScriptedProvider::new(vec![ScriptedReply::text("warm answer")])
            .with_chat_script(
                ASK,
                vec![ScriptedReply::Cancelling {
                    observed: observed.clone(),
                    finish: finish.clone(),
                }],
            );
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        warm_chat(&engine, &fixture).await;
        let task = create_task(&engine, "Doomed task").await;
        let table = engine.service.runtime.task_driver(ROOT).unwrap();
        table
            .enqueue_turn(
                &task.task_id,
                crate::orchestration::driver::TaskTurnRequest {
                    instruction: ASK.to_string(),
                    background: None,
                    params: turn_params(&engine).await,
                },
            )
            .unwrap();
        crate::test_rpc::wait_for_requests(&provider, 2).await;
        // An Arc held across the delete: a late caller's path.
        let held_collection = collection(&engine);
        let collection_dir = fixture.data_dir.path().join("orchestration").join(ROOT);
        let ledger = fixture
            .data_dir
            .path()
            .join("usage")
            .join(format!("{ROOT}.jsonl"));
        assert!(
            collection_dir.exists(),
            "the collection must exist before the delete"
        );
        assert!(ledger.exists(), "the warmup booked the root ledger");

        // The delete, mid-run: the fence lands first.
        engine
            .handle(methods::MUTATE, json!({"op": "deleteChat", "chatId": ROOT}))
            .await
            .unwrap();
        // The fence's cancel reached the live turn.
        tokio::time::timeout(WAIT, observed.notified())
            .await
            .expect("the delete fence never cancelled the live turn");
        // The collection refused the write through the held Arc already.
        let error = held_collection
            .apply_task_action(&task.task_id, TaskAction::Queue)
            .unwrap_err();
        assert!(
            matches!(error, crate::orchestration::store::StoreError::Fenced(_)),
            "{error:?}"
        );

        // The late callback: the cancelled turn unwinds, its driver tries
        // to settle and book against the deleted root.
        finish.notify_one();
        assert_no_new_requests(&provider, 2).await;

        // Nothing came back: no collection directory, no live ledger.
        assert!(
            !collection_dir.exists(),
            "a late callback resurrected the deleted collection"
        );
        assert!(
            !ledger.exists(),
            "a late callback resurrected the deleted root's ledger"
        );
        assert!(
            !engine
                .service
                .runtime
                .chats
                .read()
                .unwrap()
                .iter()
                .any(|chat| chat.id == ROOT),
            "the deleted root stayed in the registry"
        );
    }

    /// The delete-Space path funnels through the same fence: deleting a
    /// space removes its chats' task collections with them.
    #[tokio::test]
    async fn orchestration_lifecycle_deleting_the_space_removes_its_chats_task_collections() {
        let fixture = Fixture::new();
        let provider = ScriptedProvider::new(vec![ScriptedReply::text("warm answer")]);
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        engine
            .handle(
                methods::MUTATE,
                json!({
                    "op": "createSpace",
                    "spaceId": "space-x",
                    "deviceId": "device-x",
                    "path": fixture.cwd(),
                }),
            )
            .await
            .unwrap();
        engine
            .handle(
                methods::MUTATE,
                json!({"op": "createChat", "chatId": "chat-2", "spaceId": "space-x"}),
            )
            .await
            .unwrap();
        let collection = engine.service.runtime.task_collection("chat-2").unwrap();
        collection.create_task(seed("Space task"), b"").unwrap();
        let dir = fixture.data_dir.path().join("orchestration").join("chat-2");
        assert!(dir.exists());

        engine
            .handle(
                methods::MUTATE,
                json!({"op": "deleteSpace", "spaceId": "space-x"}),
            )
            .await
            .unwrap();
        assert!(
            !dir.exists(),
            "deleting the space left its chat's task collection behind"
        );
        assert!(
            engine.service.runtime.task_collection("chat-2").is_err(),
            "the deleted chat's collection still resolves"
        );
    }

    /// The fence covers a table held across the delete even without a
    /// live turn: its sends refuse, and the drivers are stopped.
    #[tokio::test]
    async fn orchestration_lifecycle_a_fenced_table_refuses_new_sends() {
        let fixture = Fixture::new();
        let provider = ScriptedProvider::new(vec![ScriptedReply::text("warm answer")])
            .with_chat_script(ASK, vec![ScriptedReply::text("task answer")]);
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        warm_chat(&engine, &fixture).await;
        let task = create_task(&engine, "Fenced task").await;
        let table: Arc<TaskRunTable> = engine.service.runtime.task_driver(ROOT).unwrap();
        let held_collection = collection(&engine);

        engine.service.runtime.remove_chat(ROOT);
        assert!(
            !table
                .enqueue_turn(
                    &task.task_id,
                    crate::orchestration::driver::TaskTurnRequest {
                        instruction: ASK.to_string(),
                        background: None,
                        params: turn_params(&engine).await,
                    },
                )
                .is_ok(),
            "a fenced table accepted a new send"
        );
        let error = held_collection
            .create_task(seed("After delete"), b"")
            .unwrap_err();
        assert!(matches!(
            error,
            crate::orchestration::store::StoreError::Fenced(_)
        ));
    }

    /// The fence's write-off at its own seam: a live turn whose chat
    /// runtime the delete fence flags removed writes nothing afterwards —
    /// no History line, no transcript entry — so nothing it attempts
    /// after the directory removal can recreate the task documents. This
    /// is the guard the abort of the driver task cannot stand in for: a
    /// write already past its own removed check finishes under the same
    /// persistence lock the fence holds, and every later write checks the
    /// flag.
    #[tokio::test]
    async fn orchestration_lifecycle_a_fenced_turn_writes_nothing_afterwards() {
        let fixture = Fixture::new();
        let chat = Arc::new(crate::agent::ChatRuntime::load(
            fixture.data_dir.path(),
            "task-doc",
            "device-test",
        ));
        let interrupt = crate::orchestration::runtime::TaskTurnInterrupt::new();
        *interrupt
            .chat
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(chat.clone());
        assert!(!chat.is_removed());

        interrupt.fence_chat();
        assert!(
            chat.is_removed(),
            "the fence must flag the turn's writes off"
        );

        // Everything a winding-down turn might still attempt: a History
        // append, a transcript entry, a tool-intent journal line.
        chat.append_history(user_message("a late write", 1));
        chat.transcript
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .push(holt_doc::SessionMessageEntry {
                id: "late-entry".into(),
                role: holt_doc::MessageRole::User,
                parts: vec![holt_doc::MessagePart::Text {
                    id: "t0".into(),
                    text: "a late entry".into(),
                }],
                created_at: 1,
                device_id: "device-test".into(),
                status: None,
                continuation_of: None,
            });
        chat.persist_entry("late-entry");
        chat.record_tool_intent("call-1", "ls").unwrap();

        let history = fixture
            .data_dir
            .path()
            .join("history")
            .join("task-doc.jsonl");
        let transcript = fixture
            .data_dir
            .path()
            .join("transcripts")
            .join("task-doc.jsonl");
        assert!(
            !history.exists() && !transcript.exists(),
            "a fenced turn wrote documents back: {history:?} {transcript:?}"
        );
    }
}
