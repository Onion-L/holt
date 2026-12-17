//! The task run driver (dynamic-orchestration tech design §3.2, §3.3 pt 5,
//! §3.5; slice ① task 06): per main chat one run table owning one
//! executor per task, plus the root's admission limit over the
//! engine-wide eight-slot budget the `Agent` children share.
//!
//! What the table guarantees:
//!
//! - **One History writer per task.** A task's turns drain under a
//!   per-task gate that admits at most one driver at a time (§3.2: 任一
//!   任务同时只有一个写 History 的执行者). A send that lands while a turn
//!   runs queues its turn behind the running one instead of spawning a
//!   second driver. The gate permit is dropped only while the queue lock
//!   is still held on the way out, so a send can never slip a turn into
//!   the gap behind a driver's empty check.
//! - **Idle costs nothing.** A driver exits the moment nothing is queued
//!   — no polling loop, no model requests while idle. The next send
//!   spawns a fresh driver.
//! - **The record leads the run.** Each turn is checked for runnability
//!   and queued in the record (`Queue` → waiting for a slot) before any
//!   slot is taken, and its run id lands (`BeginRun`) before the model is
//!   called (§3.2: 启动前先落盘 runId 和本轮输入). Settlement commits
//!   only after the turn returned — its documents and its metered calls
//!   (booked to the root chat's ledger, the usage slice) are already
//!   durable, so the settle is the last write
//!   (§3.2: 结算先持久化对话与证据，再提交结果引用和下一状态).
//! - **Admission order.** Runnability first, then the task's same-root
//!   prerequisites ([`crate::orchestration::dependencies`], task 27: an
//!   unmet one parks the turn before any slot is taken — 先满足依赖再分配
//!   名额), then the root's own limit (default three, adjustable one
//!   through eight — lowering never kills a running task), then one of
//!   the engine-wide slots children also draw from (§3.5). A cancel, a
//!   failure, or an abnormal exit releases what it held by drop; the
//!   next run re-acquires.
//!
//! Supplement delivery rides the same table (§3.3 pt 5, the inbox slice):
//! a delivery queues a **drain turn** ([`QueuedTurn::Inbox`]) whose
//! instruction is composed at pop time from the supplements still
//! unprocessed — the live run absorbs everything it can at its own
//! tool-round boundaries (the `prepare_next_turn` hook), so the drain
//! turn either carries what no boundary reached as a follow-up round or
//! skips itself without a model request.
//!
//! The lifecycle slice ([`crate::orchestration::lifecycle`]) stops and
//! continues tasks above this table: a stop lands its flag in the record
//! first, then withdraws queued work ([`TaskRunTable::cancel_wait`]) and
//! cancels the live turn through the executor's parked interrupt handle;
//! the settle ([`settle_turn`]) closes the stop once the cancelled turn's
//! cleanup returned. A mid-flight turn's writes are fenced the same way
//! when the root chat is deleted ([`TaskRunTable::fence_for_delete`]).
//!
//! Deliberately out of this module: the dependency edges themselves —
//! their establishment, their judgment, and the pass wake live in
//! [`crate::orchestration::dependencies`]; the driver only parks a turn
//! whose judgment blocks, re-judging on each wake. Review driving is a
//! later slice. The model pieces of a turn ride the request: they are
//! resolved by the caller at send time, the way Turn admission resolves
//! its own — the provider adapter and the skills catalog live with the
//! RPC service, not the agent runtime. Development opened from inside a
//! run queues its turn here too ([`crate::orchestration::development`]).

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use holt_proto::{TaskFailureKind, TaskOutcome, TaskPhase, TaskWaitReason};
use tokio::sync::{Notify, Semaphore, watch};
use tokio_util::sync::CancellationToken;

use crate::agent::{AgentRuntime, TurnEnd};
use crate::orchestration::model::{TaskAction, TransitionError};
use crate::orchestration::runtime::{
    TaskRunParams, TaskTurnInput, TaskTurnInterrupt, TaskTurnOutcome, run_task_turn,
};
use crate::orchestration::snapshot::TaskBackground;
use crate::orchestration::store::StoreError;
use crate::subagents::MAX_RUNNING_CHILDREN;

/// The per-root parallel default (dynamic-orchestration §3.5, PRD §8:
/// 默认每个主聊天并行 3 项，可调至 1–8).
pub(crate) const DEFAULT_TASK_PARALLEL_RUNS: usize = 3;

/// One queued task turn: what a send hands the driver. The instruction is
/// the turn's user message; the background is the task's immutable
/// starting document — a first-turn-only caller decision (§3.3 pt 3:
/// passed once, never again). The params are the send-time resolution of
/// the model pieces, the way Turn admission resolves its own.
pub(crate) struct TaskTurnRequest {
    pub(crate) instruction: String,
    pub(crate) background: Option<TaskBackground>,
    pub(crate) params: TaskRunParams,
}

/// One item in a task's turn queue. A send carries everything its run
/// needs; a drain turn carries only the run's model pieces — its
/// instruction is composed at pop time from the supplements still
/// unprocessed (§3.3 pt 5), so a supplement the live run already absorbed
/// at a round boundary is never re-sent.
enum QueuedTurn {
    Send(TaskTurnRequest),
    Inbox(TaskRunParams),
}

/// One root chat's task run table (§3.2: 每任务执行者放到根聊天拥有的运
/// 行表): the per-task executors and the root's parallel limit. Opened
/// through [`AgentRuntime::task_driver`], which validates the root is a
/// registered chat and caches the instance per root.
pub(crate) struct TaskRunTable {
    runtime: Arc<AgentRuntime>,
    root_chat_id: String,
    executors: Mutex<HashMap<String, Arc<TaskExecutor>>>,
    limit: Arc<RootLimit>,
    /// Set when the table is torn down (the root chat is being deleted):
    /// further sends are refused and the drivers are stopped.
    closed: AtomicBool,
}

impl TaskRunTable {
    pub(crate) fn new(runtime: Arc<AgentRuntime>, root_chat_id: String) -> Self {
        Self {
            runtime,
            root_chat_id,
            executors: Mutex::new(HashMap::new()),
            limit: Arc::new(RootLimit::new(DEFAULT_TASK_PARALLEL_RUNS)),
            closed: AtomicBool::new(false),
        }
    }

    /// The root chat this table serves.
    #[allow(dead_code)] // the task-list slice (task 15) reads it for the concurrency control
    pub(crate) fn root_chat_id(&self) -> &str {
        &self.root_chat_id
    }

    /// Queue one turn for a task. Registration and access are checked now
    /// so a bad send fails at the send, and again in the driver so a
    /// record that moved between send and run cannot slip past. The turn
    /// runs when the task's driver reaches it — after any turn already in
    /// flight, and once a slot is free.
    pub(crate) fn enqueue_turn(
        self: &Arc<Self>,
        task_id: &str,
        request: TaskTurnRequest,
    ) -> Result<(), String> {
        if self.closed.load(Ordering::Acquire) {
            return Err(format!(
                "root chat {} no longer accepts task turns",
                self.root_chat_id
            ));
        }
        let collection = self
            .runtime
            .task_collection(&self.root_chat_id)
            .map_err(|error| error.to_string())?;
        collection
            .snapshot()
            .tasks
            .into_iter()
            .find(|task| task.task_id == task_id)
            .ok_or_else(|| format!("task {task_id} is not registered in this collection"))?;
        let executor = self.executor_for(task_id);
        executor
            .pending
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push_back(QueuedTurn::Send(request));
        self.spawn_driver(&executor);
        Ok(())
    }

    /// Queue a supplement-drain turn for a task (§3.3 pt 5): when it
    /// reaches the front, one turn is composed from every supplement
    /// still unprocessed. Nothing left to drain — the live run absorbed
    /// the supplements at its round boundaries — skips the turn without a
    /// model request. Registration and access are checked now so a bad
    /// delivery fails at the send, and again in the driver so a record
    /// that moved between send and run cannot slip past.
    pub(crate) fn enqueue_inbox_turn(
        self: &Arc<Self>,
        task_id: &str,
        params: TaskRunParams,
    ) -> Result<(), String> {
        if self.closed.load(Ordering::Acquire) {
            return Err(format!(
                "root chat {} no longer accepts task turns",
                self.root_chat_id
            ));
        }
        let collection = self
            .runtime
            .task_collection(&self.root_chat_id)
            .map_err(|error| error.to_string())?;
        let _ = collection;
        let executor = self.executor_for(task_id);
        executor
            .pending
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push_back(QueuedTurn::Inbox(params));
        self.spawn_driver(&executor);
        Ok(())
    }

    /// Withdraw a task's queued work. A turn already mid-flight is left
    /// standing — the orderly stop cancels it through the executor's
    /// interrupt handle ([`TaskRunTable::interrupt_turn`], the lifecycle
    /// slice) after the stop flag has landed in the record. When the task
    /// is sitting in the queue itself (waiting for a slot, or a queued
    /// rework), the record is stopped honestly: a stop whose cleanup is
    /// the trivially empty gap before the run began settles into `Stopped`
    /// at once. Returns whether anything was withdrawn — `false` for a
    /// task with nothing queued (no executor at all, or settled back to
    /// idle with an empty queue), so a caller can tell a real withdrawal
    /// from a no-op.
    pub(crate) fn cancel_wait(self: &Arc<Self>, task_id: &str) -> bool {
        let Some(executor) = self.executor(task_id) else {
            return false;
        };
        let withdrawn = {
            // The same lock the driver pops under: a turn is either still
            // here (dropped before its record ever queued) or already past
            // this lock with its intent in the record — there is no gap
            // where a withdrawal could miss a turn it should have caught.
            let mut pending = executor
                .pending
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let had = !pending.is_empty();
            pending.clear();
            had
        };
        if executor.in_flight.load(Ordering::Acquire) {
            return withdrawn;
        }
        // Nothing is in flight, so the task record IS the queue state —
        // a prerequisite wait included: its parked turn is queued work
        // the withdrawal takes back (task 27). The wake ends the park;
        // the driver re-reads the record and abandons the turn.
        executor.wake.notify_one();
        let Some(task) = self.task_record(task_id) else {
            return withdrawn;
        };
        let queued = matches!(task.phase, TaskPhase::Waiting | TaskPhase::Reworking)
            && task.waiting_for.is_none_or(|reason| {
                matches!(
                    reason,
                    TaskWaitReason::Slot | TaskWaitReason::Prerequisite { .. }
                )
            });
        if queued && let Ok(task) = self.apply(task_id, TaskAction::RequestStop) {
            // The stop's cleanup is trivially finished — the run never
            // began — so the stop closes at once. `run_id` rides along
            // (`None` for a task still waiting for its first run), and a
            // racing settle lands as an ordinary refusal. The stopped
            // record IS the withdrawal: the queued turn the driver already
            // popped (parked on the wait or waiting for a slot) will
            // never run.
            let _ = self.apply(
                task_id,
                TaskAction::SettleRun {
                    outcome: TaskOutcome::Stopped {
                        run_id: task.run_id.clone(),
                    },
                },
            );
            true
        } else {
            withdrawn
        }
    }

    /// Cancel a task's live turn — the lifecycle stop's interrupt step,
    /// sent only after the stop flag has landed in the record (§3.2: 停止
    /// 先写取消标志). Returns whether a turn's outcome is still to settle:
    /// the handle was live (its cleanup still has to return, and the
    /// settle closes the stop when it does), or the run already returned
    /// and the driver is inside its settle — the caller waits rather than
    /// settling alongside it. `false` means nothing of the turn is left —
    /// the caller settles the trivially finished stop itself.
    pub(crate) fn interrupt_turn(&self, task_id: &str) -> bool {
        let Some(executor) = self.executor(task_id) else {
            return false;
        };
        match executor
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            Some(interrupt) => {
                interrupt.cancel_run();
                true
            }
            // The handle is gone and the flag still stands: the run
            // returned and the driver is inside its settle (it clears the
            // flag only after the settle lands) — the stop's close rides
            // that settle.
            None => executor.in_flight.load(Ordering::Acquire),
        }
    }

    /// Stop every task run this table owns — the application-quit path.
    /// New sends are refused, queued turns are withdrawn, the live turns'
    /// tokens are cancelled, and the drivers are stopped. The records are
    /// deliberately NOT fenced or flagged removed: the app is quitting,
    /// not deleting — the documents stay exactly as the runs left them,
    /// and the lifecycle recovery sorts the phases at the next start.
    pub(crate) fn stop_all(&self) {
        self.stop_executors(false);
    }

    /// Fence the table for its root chat's deletion (§3.6 pt 5: 先封住新
    /// 动作，取消并等所有相关操作结束): new sends are refused, queued
    /// turns are withdrawn, and every live turn is neutralized — its chat
    /// runtime is flagged `removed` under the persistence lock (so no
    /// write it attempts can land after the fence) and its run token is
    /// cancelled — before the drivers are stopped. When this returns, no
    /// writer of this table can recreate the task documents, and the
    /// caller can remove the collection directory.
    pub(crate) fn fence_for_delete(&self) {
        self.stop_executors(true);
    }

    /// The teardown both callers share: refuse sends, withdraw queued
    /// turns, neutralize every live turn — cancelling its run, and, when
    /// `fence` is set, flagging its writes off first — then stop the
    /// drivers.
    fn stop_executors(&self, fence: bool) {
        self.closed.store(true, Ordering::Release);
        let executors = self
            .executors
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for executor in executors.values() {
            executor
                .pending
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clear();
            if let Some(interrupt) = executor
                .active
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take()
            {
                if fence {
                    interrupt.fence_chat();
                } else {
                    interrupt.cancel_run();
                }
            }
            if let Some(handle) = executor
                .handle
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take()
            {
                handle.abort();
            }
        }
    }

    /// Raise or lower the root's parallel limit, clamped to 1–8
    /// (dynamic-orchestration §3.5: 允许 1–8). Lowering never kills a
    /// running task: already-admitted turns keep their permits, and only
    /// admissions above the new ceiling wait.
    pub(crate) fn set_parallel_limit(&self, limit: usize) {
        self.limit.set_limit(limit);
    }

    /// The root's current parallel limit — what the task list frames carry.
    pub(crate) fn parallel_limit(&self) -> usize {
        self.limit.limit()
    }

    /// Live turns under the root's limit — the count the limit bounds.
    /// The list frames count running tasks off the records; only the tests
    /// read the live permits here.
    #[allow(dead_code)]
    pub(crate) fn running_turns(&self) -> usize {
        self.limit.running()
    }

    /// Watch one task's progress: the count of dequeued requests the
    /// driver has finished with — a turn run and settled, or refused or
    /// withdrawn before its run. The observable a caller waits on instead
    /// of polling. The task list frames supersede it for the UI; only the
    /// tests reach it directly.
    #[allow(dead_code)]
    pub(crate) fn subscribe_turns(&self, task_id: &str) -> Option<watch::Receiver<u32>> {
        self.executor(task_id).map(|executor| executor.done_rx())
    }

    /// Wake a parked prerequisite wait (task 27) — the notify a pass of
    /// one of the task's prerequisites rides
    /// ([`crate::orchestration::dependencies::prerequisite_passed`]). A
    /// permit stored while no driver parks is consumed harmlessly by the
    /// next parked wait: the re-judgment on wake, not the notify itself,
    /// decides what the task does.
    pub(crate) fn wake_waiter(&self, task_id: &str) {
        if let Some(executor) = self.executor(task_id) {
            executor.wake.notify_one();
        }
    }

    /// Resolves once the task's current driver retires — the executor
    /// drained its queue and exited, the "idle costs nothing" observable.
    /// A task that never sent resolves immediately. Supplements are
    /// delivered as drain turns queued at delivery (composed on this
    /// driver's pop, skipped when nothing is left), never re-checked
    /// through here; only the tests reach it.
    #[allow(dead_code)]
    pub(crate) async fn wait_idle(&self, task_id: &str) {
        if let Some(executor) = self.executor(task_id) {
            executor.idle.notified().await;
        }
    }

    /// The chat runtime of a task's live turn, while a turn is in flight
    /// (task 25): what a same-root-task capture reads under, so a source
    /// mid-turn contributes everything it completed so far and none of what
    /// is half-written. The runtime is cloned out under the executor's locks
    /// and both are released before the caller reads — the capture takes
    /// the run's own persistence lock from there. `None` for a task with no
    /// turn in flight: its documents are settled, and a reader takes them
    /// as they are.
    pub(crate) fn live_task_chat(&self, task_id: &str) -> Option<Arc<crate::agent::ChatRuntime>> {
        let executor = self.executor(task_id)?;
        let interrupt = executor
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()?;
        interrupt
            .chat
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// The executor for a task, created on first use. An entry is inert
    /// once its driver retires — it holds no permit and costs nothing.
    fn executor_for(&self, task_id: &str) -> Arc<TaskExecutor> {
        let mut executors = self
            .executors
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        executors
            .entry(task_id.to_string())
            .or_insert_with(|| Arc::new(TaskExecutor::new(task_id)))
            .clone()
    }

    fn executor(&self, task_id: &str) -> Option<Arc<TaskExecutor>> {
        self.executors
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(task_id)
            .cloned()
    }

    fn task_record(&self, task_id: &str) -> Option<holt_proto::ChatTask> {
        self.runtime
            .task_collection(&self.root_chat_id)
            .ok()?
            .snapshot()
            .tasks
            .into_iter()
            .find(|task| task.task_id == task_id)
    }

    fn apply(&self, task_id: &str, action: TaskAction) -> Result<holt_proto::ChatTask, String> {
        let collection = self
            .runtime
            .task_collection(&self.root_chat_id)
            .map_err(|error| error.to_string())?;
        collection
            .apply_task_action(task_id, action)
            .map_err(|error| error.to_string())
    }

    /// Withdraw every queued turn and stop the drivers of a table being
    /// torn down. The delete path fences first
    /// ([`TaskRunTable::fence_for_delete`]) and then removes the table
    /// from the runtime cache; a driver that gets past that race refuses
    /// its next turn anyway: a deleted root no longer resolves a
    /// collection, and its collection is fenced for any Arc still held.
    pub(crate) fn shutdown(&self) {
        self.closed.store(true, Ordering::Release);
        let executors = self
            .executors
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for executor in executors.values() {
            executor
                .pending
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clear();
            if let Some(handle) = executor
                .handle
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take()
            {
                handle.abort();
            }
        }
    }

    /// Start a driver for the executor unless one already holds the gate.
    /// A failing `try_acquire` means a live driver will see the queued
    /// push: its retire drops the permit only while the queue is still
    /// locked, so a push can never land in the gap behind its empty check.
    fn spawn_driver(self: &Arc<Self>, executor: &Arc<TaskExecutor>) {
        let Ok(permit) = executor.gate.clone().try_acquire_owned() else {
            return;
        };
        let runtime = self.runtime.clone();
        let root_chat_id = self.root_chat_id.clone();
        let limit = self.limit.clone();
        let executor = executor.clone();
        let handle = tokio::spawn(drive(
            runtime,
            root_chat_id,
            limit,
            executor.clone(),
            permit,
        ));
        *executor
            .handle
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(handle.abort_handle());
    }
}

/// One task's executor: the queue of turns its driver drains, and the
/// gate that keeps at most one driver alive for this task at a time.
struct TaskExecutor {
    #[allow(dead_code)] // named for the logs and the slices that key on the task
    task_id: String,
    /// Queued turns in arrival order — sends and supplement drain turns.
    /// The driver pops under this lock, and withdrawals clear under it, so
    /// a turn is either queued here or already past with its intent in the
    /// task record.
    pending: Mutex<VecDeque<QueuedTurn>>,
    /// The per-task execution gate — at most one driver at a time, hence
    /// at most one History writer (§3.2).
    gate: Arc<Semaphore>,
    /// Whether a turn is mid-flight (spanning `run_task_turn`). A
    /// withdrawal reads it to leave a running turn alone; the lifecycle
    /// stop and the delete fence read it when the interrupt handle has
    /// already been taken (the turn is between its run ending and its
    /// settle).
    in_flight: AtomicBool,
    /// The live turn's interrupt handle — parked while the turn runs, so
    /// the lifecycle stop can cancel it and the root's delete fence can
    /// cancel it and flag its writes off. `None` while nothing is in
    /// flight.
    active: Mutex<Option<Arc<TaskTurnInterrupt>>>,
    /// The count of dequeued requests the driver has finished with — a
    /// turn run and settled, or refused or withdrawn before its run. One
    /// bump per request taken off the queue.
    done_tx: watch::Sender<u32>,
    /// Notified once per driver retire.
    idle: Notify,
    /// The parked prerequisite wait's wake (task 27): a pass of one of
    /// the task's prerequisites notifies it, the parked driver re-judges,
    /// and so does a withdrawal that wakes it to abandon. A permit stored
    /// with no driver parked is consumed by the next park — harmless.
    wake: Notify,
    /// The live driver's abort handle, for the table's teardown.
    handle: Mutex<Option<tokio::task::AbortHandle>>,
}

impl TaskExecutor {
    fn new(task_id: &str) -> Self {
        let (done_tx, _) = watch::channel(0);
        Self {
            task_id: task_id.to_string(),
            pending: Mutex::new(VecDeque::new()),
            gate: Arc::new(Semaphore::new(1)),
            in_flight: AtomicBool::new(false),
            active: Mutex::new(None),
            done_tx,
            idle: Notify::new(),
            wake: Notify::new(),
            handle: Mutex::new(None),
        }
    }

    fn done_rx(&self) -> watch::Receiver<u32> {
        self.done_tx.subscribe()
    }

    fn bump_done(&self) {
        let done = self.done_tx.borrow().saturating_add(1);
        self.done_tx.send_replace(done);
    }
}

/// The root chat's parallel limit over the engine-wide slots (§3.5: 每根
/// 默认 3). A plain count with a wake — lowering keeps running tasks, so
/// a [`tokio::sync::Semaphore`] (whose permits can only ever be added)
/// would fight the shrink.
struct RootLimit {
    state: Mutex<LimitState>,
    wake: Notify,
}

struct LimitState {
    limit: usize,
    running: usize,
}

impl RootLimit {
    fn new(limit: usize) -> Self {
        Self {
            state: Mutex::new(LimitState { limit, running: 0 }),
            wake: Notify::new(),
        }
    }

    /// Take one permit, waiting while the root is at its ceiling. The
    /// wake is registered before the check, so a release that lands
    /// between check and wait is never missed.
    async fn acquire(self: &Arc<Self>) -> RootPermit {
        loop {
            let notified = self.wake.notified();
            {
                let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
                if state.running < state.limit {
                    state.running += 1;
                    return RootPermit {
                        limit: self.clone(),
                    };
                }
            }
            notified.await;
        }
    }

    fn release(&self) {
        {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            state.running = state.running.saturating_sub(1);
        }
        self.wake.notify_one();
    }

    fn set_limit(&self, limit: usize) {
        {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            state.limit = limit.clamp(1, MAX_RUNNING_CHILDREN);
        }
        self.wake.notify_one();
    }

    fn limit(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .limit
    }

    fn running(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .running
    }
}

/// One admitted turn's hold on the root's limit; the drop releases, so a
/// cancel, a failure, or an abnormal exit of the holder frees the slot.
struct RootPermit {
    limit: Arc<RootLimit>,
}

impl Drop for RootPermit {
    fn drop(&mut self) {
        self.limit.release();
    }
}

/// One live turn's holds on the root's parallel limit and the engine-wide
/// slot (dynamic-orchestration task 21). A run that waits on the user —
/// an approval, a question — gives them up for the wait and takes them
/// back before it goes on, so the root's ceiling counts working runs, not
/// waiting ones.
#[derive(Default)]
pub(crate) struct TurnSlots {
    root: Option<RootPermit>,
    global: Option<tokio::sync::OwnedSemaphorePermit>,
}

impl TurnSlots {
    fn release(&mut self) {
        self.root.take();
        self.global.take();
    }

    fn replace(&mut self, root: RootPermit, global: tokio::sync::OwnedSemaphorePermit) {
        self.root = Some(root);
        self.global = Some(global);
    }
}

/// Which task run a gate runs for (task 21): every approval it opens is
/// keyed to the task and the run, so a verdict that names either is
/// checked before it is consumed.
#[derive(Clone)]
pub(crate) struct TurnOpener {
    pub(crate) task_id: String,
    pub(crate) run_id: String,
}

impl TurnOpener {
    pub(crate) fn approval(&self) -> crate::gate::ApprovalOpener {
        crate::gate::ApprovalOpener {
            task_id: self.task_id.clone(),
            run_id: self.run_id.clone(),
        }
    }
}

/// Why a run's wait on the user ended without an answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WaitEnded {
    /// The run was stopped while it waited, or while it queued for its
    /// slots again.
    Cancelled,
    /// The engine-wide slot budget closed under the run.
    NoSlot,
}

/// A running turn's handle for waiting on the user (task 21): the record
/// says what the run waits for, the run's slots go back to the root for
/// the wait, and both come back — slots first, the run waits its turn
/// like any other — when the answer lands. The turn's own token ends the
/// wait: a stop makes every wait settle as cancelled, and an answer that
/// arrives after it finds nothing to resume.
pub(crate) struct UserWait {
    runtime: Arc<AgentRuntime>,
    root_chat_id: String,
    task_id: String,
    slots: Arc<Mutex<TurnSlots>>,
    limit: Arc<RootLimit>,
    cancel: CancellationToken,
}

impl UserWait {
    /// The run is waiting on the user: the record names the reason, and
    /// the slots are released for the wait.
    pub(crate) fn enter(&self, reason: TaskWaitReason) {
        self.slots
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .release();
        // The record moved on meanwhile (a stop racing in): visibility
        // only — the run's token is what ends the wait.
        if let Err(error) = self.mark(TaskAction::WaitFor { reason }) {
            tracing::debug!(
                target: "holt::orchestration",
                task_id = %self.task_id,
                %error,
                "a user wait's reason could not be recorded"
            );
        }
    }

    /// The user answered: the slots are taken back — waiting for room if
    /// the root is at its ceiling — then the record returns to running.
    pub(crate) async fn leave(&self) -> Result<(), WaitEnded> {
        let root = tokio::select! {
            root = self.limit.acquire() => root,
            () = self.cancel.cancelled() => return Err(WaitEnded::Cancelled),
        };
        let global = tokio::select! {
            slot = self.runtime.subagents.slots().acquire_owned() => {
                slot.map_err(|_| WaitEnded::NoSlot)?
            }
            () = self.cancel.cancelled() => return Err(WaitEnded::Cancelled),
        };
        self.slots
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .replace(root, global);
        // A record that moved on meanwhile — stopped while the run queued
        // for its slots — refuses the resume: the wait is over either way.
        self.mark(TaskAction::Resume)
            .map(|_| ())
            .map_err(|_| WaitEnded::Cancelled)
    }

    fn mark(&self, action: TaskAction) -> Result<holt_proto::ChatTask, String> {
        let collection = self
            .runtime
            .task_collection(&self.root_chat_id)
            .map_err(|error| error.to_string())?;
        collection
            .apply_task_action(&self.task_id, action)
            .map_err(|error| error.to_string())
    }
}

/// The driver loop: drain the executor's queue, one turn at a time, and
/// retire the moment nothing is queued.
async fn drive(
    runtime: Arc<AgentRuntime>,
    root_chat_id: String,
    limit: Arc<RootLimit>,
    executor: Arc<TaskExecutor>,
    gate_permit: tokio::sync::OwnedSemaphorePermit,
) {
    let task_id = executor.task_id.clone();
    // The permit is dropped while the queue lock is still held on retire,
    // closing the race with a send that fetched this executor but has not
    // pushed yet: after the lock releases, that send's `try_acquire`
    // succeeds and a fresh driver takes over.
    let mut gate_permit = Some(gate_permit);
    loop {
        let next = {
            let mut pending = executor
                .pending
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            match pending.pop_front() {
                Some(queued) => {
                    // Runnability before any slot (§3.5: 先检查可运行性，
                    // 再取名额). The queue intent lands in the record now,
                    // still under this lock, so a withdrawal that arrives
                    // later finds either the turn here or the record
                    // already queued — never a popped-and-unrecorded gap.
                    // A drain turn composes first (still under this lock):
                    // nothing unprocessed — the live run absorbed the
                    // supplements at a round boundary — skips the turn
                    // without a model request. The collection's frame lock
                    // is only ever taken while this queue lock is held,
                    // never the reverse, so no send or withdraw deadlocks.
                    let (request, drained) = match queued {
                        QueuedTurn::Send(request) => {
                            if let Err(error) = prepare_turn(&runtime, &root_chat_id, &task_id) {
                                tracing::warn!(
                                    target: "holt::orchestration",
                                    task_id = %task_id,
                                    %error,
                                    "task turn refused before its run"
                                );
                                executor.bump_done();
                                continue;
                            }
                            (request, Vec::new())
                        }
                        QueuedTurn::Inbox(params) => {
                            let collection = match runtime.task_collection(&root_chat_id) {
                                Ok(collection) => collection,
                                Err(error) => {
                                    tracing::warn!(
                                        target: "holt::orchestration",
                                        task_id = %task_id,
                                        %error,
                                        "a supplement drain turn found no collection"
                                    );
                                    executor.bump_done();
                                    continue;
                                }
                            };
                            match crate::orchestration::inbox::compose_inbox_turn(
                                &collection,
                                &task_id,
                                params,
                            ) {
                                Ok(Some((request, drained))) => {
                                    if let Err(error) =
                                        prepare_turn(&runtime, &root_chat_id, &task_id)
                                    {
                                        tracing::warn!(
                                            target: "holt::orchestration",
                                            task_id = %task_id,
                                            %error,
                                            "a supplement drain turn was refused before its run; \
                                             the supplements stay delivered"
                                        );
                                        executor.bump_done();
                                        continue;
                                    }
                                    (request, drained)
                                }
                                Ok(None) => {
                                    executor.bump_done();
                                    continue;
                                }
                                Err(error) => {
                                    tracing::warn!(
                                        target: "holt::orchestration",
                                        task_id = %task_id,
                                        %error,
                                        "a supplement drain turn could not compose; \
                                         the supplements stay delivered"
                                    );
                                    executor.bump_done();
                                    continue;
                                }
                            }
                        }
                    };
                    let request = fill_first_background(&runtime, &root_chat_id, &task_id, request);
                    Some((request, drained))
                }
                // Nothing queued: retire — the driver exits, no polling.
                None => {
                    gate_permit.take();
                    None
                }
            }
        };
        let Some((request, drained)) = next else {
            executor.idle.notify_one();
            return;
        };

        // §3.5: 先满足依赖再分配名额 — the task's same-root prerequisites
        // are judged before any slot is taken (task 27). An unmet one
        // parks the driver holding the turn: the record names the
        // prerequisite that blocks (a failure or stop included — the
        // reason shows through that task's own record), no permit is
        // held, and each wake of a pass re-judges from the collection's
        // latest records.
        if let Some(blocker) = first_unmet_prerequisite(&runtime, &root_chat_id, &task_id) {
            match wait_for_prerequisites(&runtime, &root_chat_id, &task_id, &executor, blocker)
                .await
            {
                PrerequisitePark::Admitted => {}
                PrerequisitePark::Abandoned => {
                    // A stop or a settle moved the record while parked —
                    // the turn is dropped, never revived on its own; a
                    // stop still open closes here.
                    settle_pending_stop(&runtime, &root_chat_id, &task_id);
                    executor.bump_done();
                    continue;
                }
            }
        }

        let run_id = uuid::Uuid::new_v4().to_string();
        // Admission: the root's limit first, then one of the engine-wide
        // slots children draw from too (§3.5). Both hold for the whole
        // turn; every exit path drops them, so a cancel, a failure, or an
        // abnormal exit releases what it held.
        let root_permit = limit.acquire().await;
        let global_slot = match runtime.subagents.slots().acquire_owned().await {
            Ok(slot) => slot,
            Err(error) => {
                tracing::warn!(
                    target: "holt::orchestration",
                    task_id = %task_id,
                    %error,
                    "the engine-wide slot budget refused a task run"
                );
                executor.bump_done();
                continue;
            }
        };
        // A stop or withdrawal may have landed while we waited for the
        // slots: only a phase a run may begin from proceeds. A stop still
        // open here is closed now — its cleanup is the trivially empty gap
        // before the run began.
        match current_phase(&runtime, &root_chat_id, &task_id) {
            Some(TaskPhase::Waiting | TaskPhase::Reworking) => {}
            None => {
                // The collection is gone or unreadable — the root was
                // deleted (remove_chat evicts the collection cache before
                // it aborts this table's drivers) or its frame is blocked.
                // Nothing can run and nothing can settle; the lifecycle
                // slice owns the recovery. Log it: a record left at
                // waiting-for-a-slot with no diagnostic is the shape a
                // reader cannot explain.
                tracing::warn!(
                    target: "holt::orchestration",
                    task_id = %task_id,
                    "the task's collection is gone or blocked; dropping the queued turn"
                );
                executor.bump_done();
                continue;
            }
            other => {
                if other == Some(TaskPhase::Stopping) {
                    settle_pending_stop(&runtime, &root_chat_id, &task_id);
                }
                executor.bump_done();
                continue;
            }
        }
        // The run id lands before anything runs (§3.2). BeginRun also
        // supersedes a previous run's outcome.
        let task = match apply_action(
            &runtime,
            &root_chat_id,
            &task_id,
            TaskAction::BeginRun {
                run_id: run_id.clone(),
            },
        ) {
            Ok(task) => task,
            Err(error) => {
                // A stop that raced in between the recheck and here
                // refused the run; close its settlement if still open.
                tracing::warn!(
                    target: "holt::orchestration",
                    task_id = %task_id,
                    %error,
                    "a task run could not begin"
                );
                settle_pending_stop(&runtime, &root_chat_id, &task_id);
                executor.bump_done();
                continue;
            }
        };
        if task.phase == TaskPhase::Stopping {
            // A stop landed between the recheck and BeginRun: the
            // withdrawal wins before the model is called — cleanup is
            // trivially done.
            settle_pending_stop(&runtime, &root_chat_id, &task_id);
            executor.bump_done();
            continue;
        }
        // The drained supplements ride this run's prompt: the record
        // names the run now, before anything runs (§3.2: 启动前先落盘
        // runId 和本轮输入), so a recovery replay dedupes against it and
        // never re-delivers. A stop that raced in between refuses the
        // record mid-list — the state machine has no unmark, so the
        // inputs recorded before the refusal STAY recorded as absorbed
        // by this run (their text rode this abandoned prompt; their
        // payload documents remain on disk) while the rest stay
        // delivered. Close the stop's settlement and abandon the turn.
        if !drained.is_empty()
            && let Err(error) = crate::orchestration::inbox::mark_drained(
                &runtime,
                &root_chat_id,
                &task_id,
                &run_id,
                &drained,
            )
        {
            tracing::warn!(
                target: "holt::orchestration",
                task_id = %task_id,
                %error,
                "a drain turn's supplements could not be recorded"
            );
            settle_pending_stop(&runtime, &root_chat_id, &task_id);
            executor.bump_done();
            continue;
        }
        // The interrupt handle parks on the executor before the turn
        // counts as in flight, so a stop or a delete fence that sees the
        // flag can always reach the handle (§3.3 pt 4: the lifecycle owns
        // the deliberate cancel).
        let interrupt = Arc::new(TaskTurnInterrupt::new());
        // The turn's slots ride the interrupt: a run that waits on the
        // user hands them back through it and takes them again after.
        interrupt
            .user_wait
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .replace(Arc::new(UserWait {
                runtime: runtime.clone(),
                root_chat_id: root_chat_id.clone(),
                task_id: task_id.clone(),
                slots: Arc::clone(&interrupt.slots),
                limit: limit.clone(),
                cancel: interrupt.token.clone(),
            }));
        interrupt
            .slots
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .replace(root_permit, global_slot);
        *executor
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(interrupt.clone());
        executor.in_flight.store(true, Ordering::Release);
        let review_params = request.params.clone();
        let outcome = run_task_turn(
            runtime.clone(),
            root_chat_id.clone(),
            task_id.clone(),
            TaskTurnInput {
                instruction: request.instruction,
                background: request.background,
            },
            request.params,
            Some(&interrupt),
        )
        .await;
        *executor
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
        // The settle stays under `in_flight`: the flag means "the turn's
        // outcome is still to settle", which is what a stop's
        // `interrupt_turn` fallback reads — it then waits for this settle
        // instead of settling the stop itself alongside it. The turn's
        // documents are durable by the time the settle commits — it is the
        // turn's last write — and the slots release only after it, so a
        // waiter wakes onto a settled record.
        settle_turn(&runtime, &root_chat_id, &task_id, &run_id, outcome);
        // Managed work that landed at the check enters the independent
        // review after its slots are released: the review never holds a
        // task slot or the main chat's execution lock (§3.7, task 35).
        // The executor stays busy for THIS task (one History writer); a
        // stop cancels the review through `runtime.review_runs` and the
        // late settle closes the stop below.
        let review_due = {
            let collection = runtime.task_collection(&root_chat_id).ok();
            collection
                .and_then(|collection| {
                    collection
                        .snapshot()
                        .tasks
                        .into_iter()
                        .find(|task| task.task_id == task_id)
                })
                .is_some_and(|task| {
                    task.managed
                        && task.phase == TaskPhase::PendingCheck
                        && task.unprocessed_inputs() == 0
                })
        };
        if review_due && !interrupt.token.is_cancelled() {
            interrupt
                .slots
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .release();
            crate::orchestration::review::review_pending(
                runtime.clone(),
                root_chat_id.clone(),
                task_id.clone(),
                review_params,
            )
            .await;
            settle_pending_stop(&runtime, &root_chat_id, &task_id);
        }
        executor.in_flight.store(false, Ordering::Release);
        executor.bump_done();
        // The slots go back only here, after the settle: a waiter wakes
        // onto a settled record. A run cancelled inside a user wait
        // released them already and holds nothing.
        drop(interrupt);
    }
}

/// How a parked prerequisite wait ended (task 27).
enum PrerequisitePark {
    /// Every prerequisite's latest record shows the work passed: the turn
    /// proceeds to slot admission.
    Admitted,
    /// The record moved while parked — a stop, a settlement, or a
    /// collection that went away (the delete path). The turn is
    /// abandoned; nothing revives it.
    Abandoned,
}

/// Park a turn whose prerequisites are not all passed (§3.5: 前置项未通过
/// 就等待，不占名额; task 27). The record names the first unmet
/// prerequisite, the driver holds the turn and NO slot, and each wake —
/// a pass of one of the prerequisites (the dependencies module's
/// `prerequisite_passed`), or a withdrawal that ends the park — re-judges
/// from the collection's latest records (按前置版本重新判断): a
/// prerequisite revised after its pass blocks again, and the reason
/// always names what currently blocks. The park ends `Admitted` once,
/// when every prerequisite has passed and the record is back at the slot
/// wait the admission resumes from; anything else that moved the record
/// ends it `Abandoned`. The parked driver holds the executor's gate, so
/// a push that arrives mid-wait queues behind the held turn and runs
/// after it.
async fn wait_for_prerequisites(
    runtime: &AgentRuntime,
    root_chat_id: &str,
    task_id: &str,
    executor: &Arc<TaskExecutor>,
    first_blocker: String,
) -> PrerequisitePark {
    // Name the wait before parking: the record is the queue state a stop
    // and the task list read. Every abandon point below drops the popped
    // turn — a warn, so a record left un-advanced is never silent.
    macro_rules! abandon {
        ($cause:expr) => {{
            tracing::warn!(
                target: "holt::orchestration",
                task_id = %task_id,
                cause = $cause,
                "a task turn parked on its prerequisites was dropped"
            );
            return PrerequisitePark::Abandoned;
        }};
    }
    // A refusal here is a record that moved first (a stop raced the
    // judgment) — the park is over.
    if let Err(error) = apply_action(
        runtime,
        root_chat_id,
        task_id,
        TaskAction::WaitFor {
            reason: TaskWaitReason::Prerequisite {
                task_id: first_blocker,
            },
        },
    ) {
        tracing::warn!(
            target: "holt::orchestration",
            task_id = %task_id,
            %error,
            "a task turn could not record its prerequisite wait"
        );
        return PrerequisitePark::Abandoned;
    }
    loop {
        // The wake is registered before the re-judgment, so a pass that
        // lands between check and wait is never missed.
        let notified = executor.wake.notified();
        let Ok(collection) = runtime.task_collection(root_chat_id) else {
            abandon!("the collection is gone or blocked");
        };
        let snapshot = collection.snapshot();
        let Some(record) = snapshot.tasks.iter().find(|task| task.task_id == task_id) else {
            abandon!("the record is gone from the collection");
        };
        if record.phase != TaskPhase::Waiting {
            abandon!(concat!(
                "the record moved off the queued wait while parked ",
                "(a stop, a settle, or the delete path)"
            ));
        }
        match crate::orchestration::dependencies::unmet_prerequisite(
            &snapshot.tasks,
            &record.depends_on,
        ) {
            Some(blocker) => {
                let reason = TaskWaitReason::Prerequisite {
                    task_id: blocker.clone(),
                };
                if record.waiting_for.as_ref() != Some(&reason)
                    && let Err(error) = apply_action(
                        runtime,
                        root_chat_id,
                        task_id,
                        TaskAction::WaitFor { reason },
                    )
                {
                    tracing::warn!(
                        target: "holt::orchestration",
                        task_id = %task_id,
                        %error,
                        "a parked prerequisite wait could not re-target its reason"
                    );
                    return PrerequisitePark::Abandoned;
                }
                notified.await;
            }
            None => {
                // Every prerequisite passed: back to the ordinary slot
                // wait the admission resumes from. A refusal is a record
                // that moved first — abandoned, like any other.
                if let Err(error) = apply_action(
                    runtime,
                    root_chat_id,
                    task_id,
                    TaskAction::WaitFor {
                        reason: TaskWaitReason::Slot,
                    },
                ) {
                    tracing::warn!(
                        target: "holt::orchestration",
                        task_id = %task_id,
                        %error,
                        "a parked prerequisite wait could not return to the slot wait"
                    );
                    return PrerequisitePark::Abandoned;
                }
                return PrerequisitePark::Admitted;
            }
        }
    }
}

/// The task's first unmet prerequisite, judged from the collection's
/// latest records — `None` when the task may be admitted.
fn first_unmet_prerequisite(
    runtime: &AgentRuntime,
    root_chat_id: &str,
    task_id: &str,
) -> Option<String> {
    let collection = runtime.task_collection(root_chat_id).ok()?;
    let snapshot = collection.snapshot();
    let record = snapshot.tasks.iter().find(|task| task.task_id == task_id)?;
    crate::orchestration::dependencies::unmet_prerequisite(&snapshot.tasks, &record.depends_on)
}

/// Ride the stored starting background on a task's FIRST turn (§3.3 pt 3:
/// 背景只计入模型输入，只在首轮;
/// ADR-first-turn-background-is-spliced-at-admission): when the caller
/// passed none and the task's History is still empty, the immutable
/// starting document joins the turn's model input — never the History.
/// The pop-time decision is what makes the first send requestId-safe: a
/// first send goes through the delivery path (deduplicated by requestId,
/// so a concurrent create and a retried create cannot double-send), and
/// delivery turns carry no background of their own — the "first turn" is
/// judged where the turn is
/// admitted, from the History that is about to receive it. A read failure
/// leaves the turn bare: the executor's own compaction owns the overflow,
/// exactly as for a long conversation that started here.
fn fill_first_background(
    runtime: &AgentRuntime,
    root_chat_id: &str,
    task_id: &str,
    mut request: TaskTurnRequest,
) -> TaskTurnRequest {
    if request.background.is_some() {
        return request;
    }
    let Ok(collection) = runtime.task_collection(root_chat_id) else {
        return request;
    };
    let fresh = match collection.task_history(task_id) {
        Ok(history) => history.is_empty(),
        // An unreadable History proves nothing about freshness; the turn
        // runs bare rather than splice a background onto a conversation
        // that may already hold it.
        Err(error) => {
            tracing::warn!(
                target: "holt::orchestration",
                task_id = %task_id,
                %error,
                "the task's History could not be read; the first-turn background is not spliced"
            );
            return request;
        }
    };
    if !fresh {
        return request;
    }
    match collection.task_background(task_id) {
        // Tasks created without an inherited context store a zero-byte
        // document — no background to splice, not a damaged one.
        Ok(Some(bytes)) if bytes.is_empty() => {}
        Ok(Some(bytes)) => {
            match crate::orchestration::snapshot::TaskBackground::from_json(&bytes) {
                Ok(background) => request.background = Some(background),
                Err(error) => tracing::warn!(
                    target: "holt::orchestration",
                    task_id = %task_id,
                    %error,
                    "the stored starting background could not be decoded; the turn runs bare"
                ),
            }
        }
        Ok(None) => {}
        Err(error) => tracing::warn!(
            target: "holt::orchestration",
            task_id = %task_id,
            %error,
            "the stored starting background could not be read; the turn runs bare"
        ),
    }
    request
}

/// Check runnability and queue the turn's intent in the record: an idle
/// task queues (`Queue` → waiting for a slot); an already-queued or
/// rework-queued task stays. Anything else refuses — a resting task never
/// reruns on its own (§3.2: 已停止、未开始和待审核项不自动执行), and an
/// explicit continue is the user's, not the driver's.
fn prepare_turn(runtime: &AgentRuntime, root_chat_id: &str, task_id: &str) -> Result<(), String> {
    let collection = runtime
        .task_collection(root_chat_id)
        .map_err(|error| error.to_string())?;
    let task = collection
        .snapshot()
        .tasks
        .into_iter()
        .find(|task| task.task_id == task_id)
        .ok_or_else(|| format!("task {task_id} is not registered in this collection"))?;
    match task.phase {
        TaskPhase::Idle => collection
            .apply_task_action(task_id, TaskAction::Queue)
            .map(|_| ())
            .map_err(|error| error.to_string()),
        // A slot wait, and a question wait: the answer — or a message typed
        // instead of it — resumes the task, as a typed answer moves a main
        // chat past its card. A prerequisite wait re-judges at the
        // driver's gate (task 27): the pop may proceed — the gate parks
        // the turn again while the prerequisite still blocks.
        TaskPhase::Waiting
            if task.waiting_for.is_none_or(|reason| {
                matches!(
                    reason,
                    TaskWaitReason::Slot
                        | TaskWaitReason::Question { card_id: _ }
                        | TaskWaitReason::Prerequisite { task_id: _ }
                )
            }) =>
        {
            Ok(())
        }
        TaskPhase::Reworking => Ok(()),
        phase => Err(format!(
            "task {task_id} is not runnable from {phase:?}; continuing it is an explicit \
             user decision"
        )),
    }
}

/// The task's phase, for the post-wait recheck.
fn current_phase(runtime: &AgentRuntime, root_chat_id: &str, task_id: &str) -> Option<TaskPhase> {
    let task = runtime
        .task_collection(root_chat_id)
        .ok()?
        .snapshot()
        .tasks
        .into_iter()
        .find(|task| task.task_id == task_id)?;
    Some(task.phase)
}

fn apply_action(
    runtime: &AgentRuntime,
    root_chat_id: &str,
    task_id: &str,
    action: TaskAction,
) -> Result<holt_proto::ChatTask, String> {
    let collection = runtime
        .task_collection(root_chat_id)
        .map_err(|error| error.to_string())?;
    collection
        .apply_task_action(task_id, action)
        .map_err(|error| error.to_string())
}

/// Close a stop whose cleanup already finished (the turn never began, or
/// its result was dropped as late): `Stopping` settles into `Stopped`.
fn settle_pending_stop(runtime: &AgentRuntime, root_chat_id: &str, task_id: &str) {
    let Some(task) = runtime
        .task_collection(root_chat_id)
        .ok()
        .map(|collection| collection.snapshot())
        .and_then(|snapshot| {
            snapshot
                .tasks
                .into_iter()
                .find(|task| task.task_id == task_id)
        })
    else {
        return;
    };
    if task.phase != TaskPhase::Stopping {
        return;
    }
    let outcome = TaskOutcome::Stopped {
        run_id: task.run_id.clone(),
    };
    if let Err(error) = apply_action(
        runtime,
        root_chat_id,
        task_id,
        TaskAction::SettleRun { outcome },
    ) {
        tracing::warn!(
            target: "holt::orchestration",
            task_id = %task_id,
            %error,
            "a stop's settlement could not land"
        );
    }
}

/// Settle one finished turn. The turn's documents are durable by the time
/// this runs (the run loop wrote them), so this commit is the last write
/// of the turn — and the turn's metered calls book into the root chat's
/// ledger before it (§3.2: 结算先持久化对话与证据，再提交…下一状态; §3.7:
/// 以根聊天归账). A clean run completes; a failed run keeps a short reason;
/// a run cut off without terminal evidence is interrupted; a storage
/// failure mid-turn keeps the files and records the failure — never an
/// automatic rerun (§3.2). A turn that refused to start (`Err`) after its
/// `BeginRun` landed — the root lost its working directory, the storage
/// fence refused it — settles as the failure it is, so the record never
/// rests on a run that cannot happen.
fn settle_turn(
    runtime: &AgentRuntime,
    root_chat_id: &str,
    task_id: &str,
    run_id: &str,
    outcome: Result<TaskTurnOutcome, String>,
) {
    // The turn's metered calls land in the root ledger before the record
    // commits: the usage is the turn's evidence, and a stop that raced the
    // settle or a settlement replay does not un-happen a call the provider
    // reported. A turn that refused before any model call books nothing.
    let usage_records = match &outcome {
        Ok(outcome) => outcome.usage_records.clone(),
        Err(_) => Vec::new(),
    };
    crate::usage::book_task_usage(runtime, root_chat_id, task_id, Some(run_id), usage_records);
    let collection = match runtime.task_collection(root_chat_id) {
        Ok(collection) => collection,
        Err(error) => {
            tracing::warn!(
                target: "holt::orchestration",
                task_id = %task_id,
                %error,
                "the task's collection disappeared before a settle"
            );
            return;
        }
    };
    // A stop requested while the turn ran wins over whatever the turn
    // returned (§3.2: the cancel flag is down, the cleanup has now
    // finished — the stop settles, written work stays). The result the
    // cancelled run produced is late by the flag and carries no weight;
    // the fence case (a deleted root's leftover settle) is refused at the
    // collection before this read.
    let stopping = current_phase(runtime, root_chat_id, task_id) == Some(TaskPhase::Stopping);
    let action = if stopping {
        TaskAction::SettleRun {
            outcome: TaskOutcome::Stopped {
                run_id: Some(run_id.to_string()),
            },
        }
    } else {
        match outcome {
            Ok(outcome) => {
                if matches!(outcome.end, TurnEnd::Interrupted) {
                    TaskAction::MarkInterrupted
                } else if let Some(error) = outcome.persistence_error {
                    TaskAction::SettleRun {
                        outcome: TaskOutcome::Failed {
                            run_id: run_id.to_string(),
                            reason: short_reason(&format!(
                                "the task's documents could not be saved ({error})"
                            )),
                            failure: TaskFailureKind::Storage,
                        },
                    }
                } else if let Some(card_id) = outcome.question.clone() {
                    // The run asked the user and stopped for the answer
                    // (task 21): it stays open, waiting on its card — the
                    // answer resumes it, and only that.
                    TaskAction::WaitFor {
                        reason: TaskWaitReason::Question { card_id },
                    }
                } else {
                    match outcome.end {
                        TurnEnd::Succeeded => TaskAction::SettleRun {
                            outcome: TaskOutcome::Completed {
                                run_id: run_id.to_string(),
                            },
                        },
                        TurnEnd::Failed { reason } => TaskAction::SettleRun {
                            outcome: TaskOutcome::Failed {
                                run_id: run_id.to_string(),
                                reason: short_reason(&reason),
                                failure: TaskFailureKind::Model,
                            },
                        },
                        TurnEnd::Interrupted => unreachable!("handled above"),
                    }
                }
            }
            Err(refusal) => TaskAction::SettleRun {
                outcome: TaskOutcome::Failed {
                    run_id: run_id.to_string(),
                    reason: short_reason(&refusal),
                    failure: refusal_failure_kind(&refusal),
                },
            },
        }
    };
    if let Err(error) = collection.apply_task_action(task_id, action) {
        // A stop that landed between the phase read above and this apply
        // still wins: the now-late result is refused and the stop's
        // settlement closes here, after the turn's cleanup finished. A
        // settlement replay is an idempotent no-op. Anything else is a
        // record the driver could not move — logged, never forced.
        match &error {
            StoreError::Transition(TransitionError::LateResult { .. }) => {
                settle_pending_stop(runtime, root_chat_id, task_id)
            }
            StoreError::Transition(TransitionError::DuplicateSettlement { .. }) => {}
            error => tracing::warn!(
                target: "holt::orchestration",
                task_id = %task_id,
                %error,
                "a finished task turn could not settle"
            ),
        }
    }
}

/// What a run's refusal to start was (task 15's failure kinds): a
/// document that could not be saved is a storage failure, a working
/// directory or worktree that could not be prepared is a preparation
/// failure, and everything else — a refused record, an unregistered task,
/// a gate — is a refusal the user can read in the reason.
fn refusal_failure_kind(refusal: &str) -> TaskFailureKind {
    if refusal.contains("could not be saved") {
        TaskFailureKind::Storage
    } else if refusal.contains("worktree") || refusal.contains("working directory") {
        TaskFailureKind::Preparation
    } else {
        TaskFailureKind::Refused
    }
}

/// The short engine-authored reason an outcome carries for display — the
/// first line of a diagnostic, bounded.
fn short_reason(reason: &str) -> String {
    let line = reason.lines().next().unwrap_or("run failed").trim();
    line.chars().take(240).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::Duration;

    use serde_json::json;

    use crate::test_rpc::{Fixture, ScriptedProvider, ScriptedReply};
    use holt_proto::{TaskAccess, TaskCreator, TaskSeed, TaskSource};
    use holt_rpc::{RpcReply, RpcService as _};

    use crate::orchestration::store::TaskCollection;

    const ROOT: &str = "chat-1";
    /// How long "nothing arrives" waits before passing (the terminal-event
    /// module's shape): the bounded absence window.
    const NO_EVENT: Duration = Duration::from_millis(300);
    const WAIT: Duration = Duration::from_secs(10);
    const WARMUP: &str = "warm the chat cwd";
    const ASK_1: &str = "Where is the search box placement decided?";
    const ASK_2: &str = "And what did the sidebar discussion conclude?";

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

    /// The inherited background: one completed exchange, extracted the way
    /// the snapshot slice does and frozen into the background document.
    fn background_document() -> Vec<u8> {
        crate::orchestration::snapshot::extract(
            vec![
                user_message(
                    "We decided the search entry lives in the sidebar settings file.",
                    1,
                ),
                assistant_text("Confirmed: sidebar settings own the entry point."),
            ],
            TaskSource::Root,
            0,
        )
        .to_json()
        .unwrap()
    }

    fn user_message(text: &str, timestamp: i64) -> holt_core::agent::types::AgentMessage {
        use holt_core::ai::types::{RoleUser, UserContent, UserMessage};
        holt_core::agent::types::AgentMessage::User(UserMessage {
            role: RoleUser,
            timestamp,
            content: UserContent::Text(text.to_string()),
        })
    }

    fn assistant_text(text: &str) -> holt_core::agent::types::AgentMessage {
        use holt_core::ai::types::{AssistantContent, AssistantMessage, TextContent};
        holt_core::agent::types::AgentMessage::Assistant(Box::new(AssistantMessage {
            content: vec![AssistantContent::Text(TextContent {
                text: text.to_string(),
                ..Default::default()
            })],
            timestamp: 2,
            ..Default::default()
        }))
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
        let background = background_document();
        collection(engine)
            .create_task(seed(title), &background)
            .unwrap()
    }

    /// The send-time resolution of a task turn's model pieces — the shape
    /// the RPC slice will resolve at send time.
    async fn turn_request(engine: &crate::LocalEngine, instruction: &str) -> TaskTurnRequest {
        let (model, api_key) = engine
            .service
            .providers
            .model_with_key("openai", "openai/gpt-5.4")
            .await;
        TaskTurnRequest {
            instruction: instruction.to_string(),
            background: None,
            params: TaskRunParams {
                model: model.unwrap(),
                api_key: api_key.expect("fixture pins the key"),
                reasoning: None,
                search_backend: None,
                skills: engine.service.skills.clone(),
            },
        }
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

    async fn wait_progress(rx: &mut watch::Receiver<u32>, count: u32) {
        while *rx.borrow() < count {
            tokio::time::timeout(WAIT, rx.changed())
                .await
                .expect("timed out waiting for the driver's progress")
                .expect("the driver dropped the progress watch");
        }
    }

    async fn wait_running(table: &TaskRunTable, count: usize) {
        let deadline = std::time::Instant::now() + WAIT;
        while table.running_turns() != count {
            assert!(
                std::time::Instant::now() < deadline,
                "the root's running count never reached {count} (saw {})",
                table.running_turns()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// The collection frame's version is the commit counter the driver's
    /// record writes bump: waiting past a baseline is the deterministic
    /// signal that a queued turn's `Queue` landed.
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
    /// already seen (the terminal-event module's NO_EVENT shape, aimed at
    /// the provider).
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

    /// AC-01: concurrent sends drive ONE executor over ONE History — the
    /// second send queues behind the running turn instead of spawning a
    /// second driver, both turns run in order on the same History, and an
    /// idle task makes no model requests at all.
    #[tokio::test]
    async fn orchestration_driver_concurrent_sends_drive_one_executor_over_one_history() {
        let fixture = Fixture::new();
        let gate = Arc::new(tokio::sync::Notify::new());
        let provider = ScriptedProvider::new(vec![ScriptedReply::text("warm answer")])
            .with_chat_script(
                ASK_1,
                vec![ScriptedReply::gated(gate.clone(), "first findings")],
            )
            .with_chat_script(ASK_2, vec![ScriptedReply::text("second findings")]);
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        warm_chat(&engine, &fixture).await;
        let task = create_task(&engine, "Search box").await;
        let table = engine.service.runtime.task_driver(ROOT).unwrap();
        let background = TaskBackground::from_json(&background_document()).unwrap();

        // The first send runs immediately; its inherited background rides
        // the model input through the driver's request.
        let mut first = turn_request(&engine, ASK_1).await;
        first.background = Some(background);
        table.enqueue_turn(&task.task_id, first).unwrap();
        crate::test_rpc::wait_for_requests(&provider, 2).await;
        let first_request = &provider.requests()[1];
        assert!(
            crate::test_rpc::summarize(&first_request.messages)
                .iter()
                .any(|message| message.contains("Inherited context")),
            "the driver dropped the turn's background: {:?}",
            crate::test_rpc::summarize(&first_request.messages)
        );

        // A concurrent send while the first turn is gated: it must queue,
        // never spawn a second driver — no request for the second turn may
        // appear while the first holds the executor.
        let mut progress = table.subscribe_turns(&task.task_id).unwrap();
        table
            .enqueue_turn(&task.task_id, turn_request(&engine, ASK_2).await)
            .unwrap();
        assert_no_new_requests(&provider, 2).await;

        // The gate opens: turn one settles and turn two runs on the SAME
        // History — its model input carries the first exchange.
        gate.notify_one();
        wait_progress(&mut progress, 2).await;
        table.wait_idle(&task.task_id).await;
        crate::test_rpc::wait_for_requests(&provider, 3).await;
        let second_request = &provider.requests()[2];
        let summarized = crate::test_rpc::summarize(&second_request.messages);
        assert!(
            summarized
                .iter()
                .any(|message| message.contains("first findings")),
            "the second turn lost the first turn's exchange: {summarized:?}"
        );
        assert!(
            summarized.iter().any(|message| message.contains(ASK_2)),
            "the second turn's ask missing: {summarized:?}"
        );
        assert!(
            !summarized
                .iter()
                .any(|message| message.contains("Inherited context")),
            "the background was re-copied on a later turn: {summarized:?}"
        );

        // Idle: with the queue drained the driver is gone — no request
        // count movement, and the record rests at idle with the completed
        // run recorded.
        assert_no_new_requests(&provider, 3).await;
        let record = task_record(&engine, &task.task_id);
        assert_eq!(record.phase, TaskPhase::Idle, "{record:?}");
        assert!(
            matches!(record.outcome, Some(TaskOutcome::Completed { .. })),
            "{record:?}"
        );
        let history = collection(&engine).task_history(&task.task_id).unwrap();
        assert_eq!(
            history.len(),
            4,
            "both exchanges in one History: {history:?}"
        );
        assert_eq!(record.revision, holt_proto::INITIAL_REVISION);
    }

    /// AC-02, withdrawal half: a full budget queues the next task (its
    /// record waits for a slot, the model hears nothing), and cancelling
    /// the waiting item stops the task honestly — the freed slot skips it
    /// without a model call.
    #[tokio::test]
    async fn orchestration_driver_a_full_budget_queues_the_next_task_and_a_cancel_withdraws_it() {
        let fixture = Fixture::new();
        let gates: Vec<_> = (0..3)
            .map(|_| Arc::new(tokio::sync::Notify::new()))
            .collect();
        let provider = ScriptedProvider::new(vec![ScriptedReply::text("warm answer")])
            .with_chat_script(
                "first task ask",
                vec![ScriptedReply::gated(gates[0].clone(), "one")],
            )
            .with_chat_script(
                "second task ask",
                vec![ScriptedReply::gated(gates[1].clone(), "two")],
            )
            .with_chat_script(
                "third task ask",
                vec![ScriptedReply::gated(gates[2].clone(), "three")],
            );
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        warm_chat(&engine, &fixture).await;
        let mut tasks = Vec::new();
        for index in 0..4 {
            tasks.push(create_task(&engine, &format!("Task {index}")).await);
        }
        let table = engine.service.runtime.task_driver(ROOT).unwrap();

        // Fill the default budget of three: the three gated turns hold it.
        for (index, ask) in ["first task ask", "second task ask", "third task ask"]
            .into_iter()
            .enumerate()
        {
            table
                .enqueue_turn(&tasks[index].task_id, turn_request(&engine, ask).await)
                .unwrap();
        }
        crate::test_rpc::wait_for_requests(&provider, 4).await;
        let baseline = collection(&engine).snapshot().version;

        // The fourth send queues: the record waits for a slot before any
        // slot is taken, and the model hears nothing.
        table
            .enqueue_turn(
                &tasks[3].task_id,
                turn_request(&engine, "fourth task ask").await,
            )
            .unwrap();
        wait_frame_version(&engine, baseline).await;
        let waiting = task_record(&engine, &tasks[3].task_id);
        assert_eq!(waiting.phase, TaskPhase::Waiting, "{waiting:?}");
        assert_eq!(
            waiting.waiting_for,
            Some(TaskWaitReason::Slot),
            "{waiting:?}"
        );
        assert_no_new_requests(&provider, 4).await;

        // Cancel the waiting item: the withdraw stops the task honestly —
        // the stop lands before any run began, so the run id is none.
        assert!(table.cancel_wait(&tasks[3].task_id));
        // Release a slot: the cancelled task's driver skips it — no model
        // call, the record rests at stopped.
        gates[0].notify_one();
        let mut progress = table.subscribe_turns(&tasks[3].task_id).unwrap();
        wait_progress(&mut progress, 1).await;
        let stopped = task_record(&engine, &tasks[3].task_id);
        assert_eq!(stopped.phase, TaskPhase::Stopped, "{stopped:?}");
        // A stop that landed before any run began records no run outcome
        // and keeps no run id — the task rests, nothing to settle.
        assert_eq!(stopped.run_id, None, "{stopped:?}");
        assert_eq!(stopped.waiting_for, None, "{stopped:?}");
        assert_eq!(stopped.outcome, None, "{stopped:?}");
        assert_no_new_requests(&provider, 4).await;

        // The first task settled through its released gate; the record
        // shows it and the driver is idle.
        let mut settled = table.subscribe_turns(&tasks[0].task_id).unwrap();
        wait_progress(&mut settled, 1).await;
        let done = task_record(&engine, &tasks[0].task_id);
        assert_eq!(done.phase, TaskPhase::Idle, "{done:?}");
        for gate in &gates[1..] {
            gate.notify_one();
        }
    }

    /// AC-02, resumption half: a released slot resumes the queue, and a
    /// budget full of blocked tasks leaves the main chat's answer path
    /// free — a main prompt completes while every slot is held.
    #[tokio::test]
    async fn orchestration_driver_a_released_slot_resumes_the_queue_and_the_main_path_stays_free() {
        let fixture = Fixture::new();
        let gates: Vec<_> = (0..3)
            .map(|_| Arc::new(tokio::sync::Notify::new()))
            .collect();
        let provider = ScriptedProvider::new(vec![
            ScriptedReply::text("warm answer"),
            ScriptedReply::text("main answer while tasks block"),
        ])
        .with_chat_script(
            "first task ask",
            vec![ScriptedReply::gated(gates[0].clone(), "one")],
        )
        .with_chat_script(
            "second task ask",
            vec![ScriptedReply::gated(gates[1].clone(), "two")],
        )
        .with_chat_script(
            "third task ask",
            vec![ScriptedReply::gated(gates[2].clone(), "three")],
        )
        .with_chat_script("fifth task ask", vec![ScriptedReply::text("five")]);
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        warm_chat(&engine, &fixture).await;
        let mut tasks = Vec::new();
        for index in 0..4 {
            tasks.push(create_task(&engine, &format!("Independent {index}")).await);
        }
        let table = engine.service.runtime.task_driver(ROOT).unwrap();
        for (index, ask) in ["first task ask", "second task ask", "third task ask"]
            .into_iter()
            .enumerate()
        {
            table
                .enqueue_turn(&tasks[index].task_id, turn_request(&engine, ask).await)
                .unwrap();
        }
        crate::test_rpc::wait_for_requests(&provider, 4).await;

        // While every slot is held by blocked task turns, the main chat
        // still answers: its Turn settles on its own path.
        let RpcReply::Stream(mut events) = engine
            .handle(holt_rpc::methods::WATCH_TURN_TERMINAL_EVENTS, json!({}))
            .await
            .unwrap()
        else {
            panic!("WatchTurnTerminalEvents did not return a stream");
        };
        crate::test_rpc::run_prompt(&engine, ROOT, &fixture.cwd(), "a main chat question").await;
        let frame = crate::test_rpc::next_frame(&mut events).await;
        assert_eq!(frame["outcome"], "succeeded", "{frame}");
        assert_eq!(provider.requests().len(), 5);

        // A further send queues behind the held budget and stays there.
        let baseline = collection(&engine).snapshot().version;
        table
            .enqueue_turn(
                &tasks[3].task_id,
                turn_request(&engine, "fifth task ask").await,
            )
            .unwrap();
        wait_frame_version(&engine, baseline).await;
        assert_no_new_requests(&provider, 5).await;

        // One gate releases: its slot frees, the queued task is admitted
        // and runs to its own settle.
        gates[1].notify_one();
        let mut progress = table.subscribe_turns(&tasks[3].task_id).unwrap();
        wait_progress(&mut progress, 1).await;
        crate::test_rpc::wait_for_requests(&provider, 6).await;
        let admitted = task_record(&engine, &tasks[3].task_id);
        assert_eq!(admitted.phase, TaskPhase::Idle, "{admitted:?}");
        assert!(
            matches!(admitted.outcome, Some(TaskOutcome::Completed { .. })),
            "{admitted:?}"
        );
        // Unwind the remaining gates so no driver parks on the test's exit.
        gates[0].notify_one();
        gates[2].notify_one();
        let mut first = table.subscribe_turns(&tasks[0].task_id).unwrap();
        let mut third = table.subscribe_turns(&tasks[2].task_id).unwrap();
        wait_progress(&mut first, 1).await;
        wait_progress(&mut third, 1).await;
    }

    /// The per-root limit: default three, clamped to one through eight,
    /// and a lowered limit never kills a running task — the running turns
    /// finish on their held permits, and the next admission waits for the
    /// lowered ceiling.
    #[tokio::test]
    async fn orchestration_driver_the_limit_clamps_and_lowering_it_spares_running_tasks() {
        let fixture = Fixture::new();
        let gates: Vec<_> = (0..5)
            .map(|_| Arc::new(tokio::sync::Notify::new()))
            .collect();
        let provider = ScriptedProvider::new(vec![ScriptedReply::text("warm answer")])
            .with_chat_script(
                "task one",
                vec![ScriptedReply::gated(gates[0].clone(), "one")],
            )
            .with_chat_script(
                "task two",
                vec![ScriptedReply::gated(gates[1].clone(), "two")],
            )
            .with_chat_script(
                "task three",
                vec![ScriptedReply::gated(gates[2].clone(), "three")],
            )
            .with_chat_script(
                "task four",
                vec![ScriptedReply::gated(gates[3].clone(), "four")],
            )
            .with_chat_script(
                "task five",
                vec![ScriptedReply::gated(gates[4].clone(), "five")],
            );
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        warm_chat(&engine, &fixture).await;
        let mut tasks = Vec::new();
        for index in 0..5 {
            tasks.push(create_task(&engine, &format!("Parallel {index}")).await);
        }
        let table = engine.service.runtime.task_driver(ROOT).unwrap();

        // The default and the clamp (dynamic-orchestration §3.5: 允许 1–8).
        assert_eq!(table.parallel_limit(), 3);
        table.set_parallel_limit(0);
        assert_eq!(table.parallel_limit(), 1);
        table.set_parallel_limit(99);
        assert_eq!(
            table.parallel_limit(),
            crate::subagents::MAX_RUNNING_CHILDREN
        );
        table.set_parallel_limit(3);

        // Three running turns hold the budget.
        for (index, ask) in ["task one", "task two", "task three"]
            .into_iter()
            .enumerate()
        {
            table
                .enqueue_turn(&tasks[index].task_id, turn_request(&engine, ask).await)
                .unwrap();
        }
        crate::test_rpc::wait_for_requests(&provider, 4).await;
        assert_eq!(table.running_turns(), 3);

        // Lowering to one spares the running three: they keep their
        // permits and run to their settles.
        table.set_parallel_limit(1);
        assert_eq!(table.parallel_limit(), 1);
        assert_eq!(table.running_turns(), 3);
        gates[0].notify_one();
        gates[1].notify_one();
        gates[2].notify_one();
        for task in tasks.iter().take(3) {
            let mut progress = table.subscribe_turns(&task.task_id).unwrap();
            wait_progress(&mut progress, 1).await;
        }
        wait_running(&table, 0).await;

        // Under the lowered ceiling exactly one task runs at a time.
        table
            .enqueue_turn(&tasks[3].task_id, turn_request(&engine, "task four").await)
            .unwrap();
        crate::test_rpc::wait_for_requests(&provider, 5).await;
        table
            .enqueue_turn(&tasks[4].task_id, turn_request(&engine, "task five").await)
            .unwrap();
        assert_no_new_requests(&provider, 5).await;
        gates[3].notify_one();
        crate::test_rpc::wait_for_requests(&provider, 6).await;
        gates[4].notify_one();
        let mut progress = table.subscribe_turns(&tasks[4].task_id).unwrap();
        wait_progress(&mut progress, 1).await;
        wait_running(&table, 0).await;
    }

    /// A failed turn records the short reason, releases its slot, and a
    /// resting task never reruns on its own — the driver refuses the next
    /// send without a model call (§3.2: 已停止…不自动执行).
    #[tokio::test]
    async fn orchestration_driver_a_failed_turn_keeps_its_reason_and_never_reruns_itself() {
        let fixture = Fixture::new();
        let provider = ScriptedProvider::new(vec![ScriptedReply::text("warm answer")])
            .with_chat_script(
                "fail ask",
                vec![ScriptedReply::Failed(
                    "the provider refused this completely".into(),
                )],
            )
            .with_chat_script("follow-up ask", vec![ScriptedReply::text("second opinion")]);
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        warm_chat(&engine, &fixture).await;
        let failing = create_task(&engine, "Failing task").await;
        let following = create_task(&engine, "Following task").await;
        let table = engine.service.runtime.task_driver(ROOT).unwrap();

        // The failing turn settles the record with the reason kept.
        table
            .enqueue_turn(&failing.task_id, turn_request(&engine, "fail ask").await)
            .unwrap();
        let mut progress = table.subscribe_turns(&failing.task_id).unwrap();
        wait_progress(&mut progress, 1).await;
        crate::test_rpc::wait_for_requests(&provider, 2).await;
        let failed = task_record(&engine, &failing.task_id);
        assert_eq!(failed.phase, TaskPhase::Failed, "{failed:?}");
        assert_eq!(
            failed.outcome,
            Some(TaskOutcome::Failed {
                run_id: failed.run_id.clone().expect("the failed run is recorded"),
                reason: "the provider refused this completely".into(),
                failure: TaskFailureKind::Model,
            }),
            "{failed:?}"
        );

        // The failure released its permit, and a different task's send
        // re-acquires immediately (§3.5: 失败…释放许可，恢复重新申请).
        wait_running(&table, 0).await;
        table
            .enqueue_turn(
                &following.task_id,
                turn_request(&engine, "follow-up ask").await,
            )
            .unwrap();
        let mut follow = table.subscribe_turns(&following.task_id).unwrap();
        wait_progress(&mut follow, 1).await;
        crate::test_rpc::wait_for_requests(&provider, 3).await;
        assert_eq!(
            task_record(&engine, &following.task_id).phase,
            TaskPhase::Idle
        );

        // A send to the resting (failed) task never reruns it: the driver
        // refuses without a model call and the record stands.
        table
            .enqueue_turn(&failing.task_id, turn_request(&engine, "retry ask").await)
            .unwrap();
        wait_progress(&mut progress, 2).await;
        let unchanged = task_record(&engine, &failing.task_id);
        assert_eq!(unchanged.phase, TaskPhase::Failed, "{unchanged:?}");
        assert_eq!(unchanged.outcome, failed.outcome, "{unchanged:?}");
        assert_no_new_requests(&provider, 3).await;
    }

    /// The withdraw's return value is honest: a task with nothing queued —
    /// one that settled back to idle with an empty queue, or one never
    /// sent at all — reports that nothing was withdrawn, so a caller can
    /// tell a real withdrawal from a no-op. (A real withdrawal returning
    /// `true` is pinned by the budget test.)
    #[tokio::test]
    async fn orchestration_driver_a_withdraw_with_nothing_queued_reports_nothing_withdrawn() {
        let fixture = Fixture::new();
        let provider = ScriptedProvider::new(vec![ScriptedReply::text("warm answer")])
            .with_chat_script("settled ask", vec![ScriptedReply::text("settled answer")]);
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        warm_chat(&engine, &fixture).await;
        let settled = create_task(&engine, "Settled task").await;
        let untouched = create_task(&engine, "Untouched task").await;
        let table = engine.service.runtime.task_driver(ROOT).unwrap();

        // A task that was never sent has no executor at all.
        assert!(!table.cancel_wait(&untouched.task_id));

        // A task that ran and settled back to idle has an executor, but
        // its queue is empty and its record rests — nothing to withdraw.
        table
            .enqueue_turn(&settled.task_id, turn_request(&engine, "settled ask").await)
            .unwrap();
        let mut progress = table.subscribe_turns(&settled.task_id).unwrap();
        wait_progress(&mut progress, 1).await;
        table.wait_idle(&settled.task_id).await;
        assert_eq!(
            task_record(&engine, &settled.task_id).phase,
            TaskPhase::Idle
        );
        assert!(!table.cancel_wait(&settled.task_id));
        // The no-op withdraw changed nothing.
        assert_eq!(
            task_record(&engine, &settled.task_id).phase,
            TaskPhase::Idle
        );
    }

    /// A send that lands while a turn runs on ANOTHER task runs on its own
    /// executor concurrently — two tasks, two drivers, both admitted under
    /// the budget, and neither blocks the other's History.
    #[tokio::test]
    async fn orchestration_driver_two_tasks_run_as_two_independent_executors() {
        let fixture = Fixture::new();
        let gate = Arc::new(tokio::sync::Notify::new());
        let provider = ScriptedProvider::new(vec![ScriptedReply::text("warm answer")])
            .with_chat_script(
                "blocked ask",
                vec![ScriptedReply::gated(gate.clone(), "blocked answer")],
            )
            .with_chat_script("free ask", vec![ScriptedReply::text("free answer")]);
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        warm_chat(&engine, &fixture).await;
        let blocked = create_task(&engine, "Blocked task").await;
        let free = create_task(&engine, "Free task").await;
        let table = engine.service.runtime.task_driver(ROOT).unwrap();

        table
            .enqueue_turn(&blocked.task_id, turn_request(&engine, "blocked ask").await)
            .unwrap();
        crate::test_rpc::wait_for_requests(&provider, 2).await;
        // The second task's send runs while the first is gated — separate
        // executors, separate Histories.
        table
            .enqueue_turn(&free.task_id, turn_request(&engine, "free ask").await)
            .unwrap();
        let mut free_progress = table.subscribe_turns(&free.task_id).unwrap();
        wait_progress(&mut free_progress, 1).await;
        crate::test_rpc::wait_for_requests(&provider, 3).await;
        assert_eq!(task_record(&engine, &free.task_id).phase, TaskPhase::Idle);
        // The blocked task is still mid-turn, untouched by its neighbor.
        assert_eq!(
            task_record(&engine, &blocked.task_id).phase,
            TaskPhase::Running
        );
        let free_history = collection(&engine).task_history(&free.task_id).unwrap();
        assert_eq!(free_history.len(), 2, "{free_history:?}");
        gate.notify_one();
        let mut blocked_progress = table.subscribe_turns(&blocked.task_id).unwrap();
        wait_progress(&mut blocked_progress, 1).await;
        assert_eq!(
            task_record(&engine, &blocked.task_id).phase,
            TaskPhase::Idle
        );
    }
}
