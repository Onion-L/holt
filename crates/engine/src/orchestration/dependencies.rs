//! The same-root execution dependencies between tasks
//! (dynamic-orchestration tech design §3.5; task 27): a task's `depends_on`
//! names same-root peers whose work must pass before its own turn is
//! admitted — 先满足依赖再分配名额. The edges are scheduling only and
//! independent of `source`, which is lineage: a task opened from another
//! task waits for nothing by that fact alone, and nothing that happens to
//! a source propagates into a task (§3.1: 只用于追溯，不传播结束或取消).
//!
//! Three pieces live here:
//!
//! - **Establishment** ([`validate_edges`]): every edge a creation seed
//!   names is validated against the collection's records — the target is
//!   a task of this root (a cross-root or made-up id is not), the creator
//!   can see it (a main-agent delegation may wait on managed tasks alone;
//!   §3.5: 受管可见性), no edge names the task itself or repeats, and
//!   following the edges from a target never leads back to the task (a
//!   cycle, multi-hop included). The same function is the load-time check:
//!   an edge the writer could not have committed is frame damage the
//!   store refuses on ([`crate::orchestration::store::TaskCollection::open`]).
//! - **Judgment** ([`unmet_prerequisite`]): the first prerequisite, in the
//!   task's own order, whose LATEST record does not show the work passed.
//!   Every judgment reads the records as they stand now — 按前置版本重新
//!   判断 — never a remembered version: a prerequisite whose objective
//!   was revised after its pass blocks again until its new work passes.
//! - **The wake** ([`prerequisite_passed`]): the transition a review
//!   result (or, until that slice, the user's check) calls when a task's
//!   work lands `Passed`. It notifies the dependents parked on the
//!   prerequisite-wait; each parked driver re-judges from the latest
//!   records and proceeds at most once — a dependent already admitted,
//!   stopped, or at rest is not a parked waiter and is never restarted by
//!   a later pass of the same prerequisite (通过后只唤醒一次). The wake is
//!   in-memory only: an application restart revives nothing (§3.2: 已停止、
//!   未开始和待审核项不自动执行) — the records keep their waits, and the
//!   next admission judges them afresh.
//!
//! The parking itself is the driver's ([`crate::orchestration::driver`]):
//! a turn whose prerequisites are unmet records the wait — naming the
//! prerequisite that blocks, a failure or stop included (等待原因可见) —
//! and holds no slot while it waits. A prerequisite's failure or stop
//! propagates nothing (§3.5: 失败或停止时说明原因，不递归取消): the
//! dependent keeps waiting and naming, and the user decides.

use std::collections::HashSet;
use std::sync::Arc;

use holt_proto::{ChatTask, ReviewVerdict, TaskCreator, TaskPhase, TaskWaitReason};

use crate::agent::AgentRuntime;

/// Why a task's `depends_on` could not be established (task 27). Nothing
/// was written: the refusal lands before the registration commits.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DependencyRefusal {
    /// The task names itself.
    #[error("task {task} cannot wait on itself")]
    SelfDependency { task: String },
    /// The same prerequisite named more than once.
    #[error("task {task} waits on {other} more than once; one edge per prerequisite")]
    DuplicateEdge { task: String, other: String },
    /// The prerequisite is not a task of this collection — another root's
    /// task or a made-up id. Dependencies stay inside the root: the
    /// collection only ever holds this root's tasks.
    #[error("task {task} waits on {other}, which is not a task of this root")]
    UnknownTarget { task: String, other: String },
    /// A main-agent delegation may wait on managed tasks alone — the main
    /// agent is published managed summaries only, so it cannot name a
    /// task it cannot see (§3.5: 校验同根、受管可见性). The user may wait
    /// on any task of the root.
    #[error(
        "task {task} is created by the main agent and waits on {other}, which is not \
             managed — the main agent sees managed tasks alone"
    )]
    TargetNotVisible { task: String, other: String },
    /// Following the edges from a target leads back to the task. Recorded
    /// as the chain it takes, targets first.
    #[error("task {task} would wait through {chain} back on itself")]
    Cycle { task: String, chain: String },
}

/// Validate the dependency edges one task carries, against the
/// collection's records. For a creation this is the seed's `depends_on`
/// with the task's freshly minted id (no record holds it yet); for the
/// load-time check it is each record's own edges with the record in the
/// frame. Checks in refusal order: a self-edge, a repeated edge, a
/// target outside the collection, a target the creator cannot see, and
/// a cycle — each prerequisite followed through the records' own edges,
/// a visited set ending any cycle the frame already holds.
pub(crate) fn validate_edges(
    tasks: &[ChatTask],
    task_id: &str,
    depends_on: &[String],
    created_by: TaskCreator,
) -> Result<(), DependencyRefusal> {
    let mut seen = HashSet::new();
    for other in depends_on {
        if other == task_id {
            return Err(DependencyRefusal::SelfDependency {
                task: task_id.to_string(),
            });
        }
        if !seen.insert(other.as_str()) {
            return Err(DependencyRefusal::DuplicateEdge {
                task: task_id.to_string(),
                other: other.clone(),
            });
        }
        let Some(target) = tasks.iter().find(|task| task.task_id == *other) else {
            return Err(DependencyRefusal::UnknownTarget {
                task: task_id.to_string(),
                other: other.clone(),
            });
        };
        if created_by == TaskCreator::MainAgent && !target.managed {
            return Err(DependencyRefusal::TargetNotVisible {
                task: task_id.to_string(),
                other: other.clone(),
            });
        }
    }
    for other in depends_on {
        let mut chain = Vec::new();
        if reaches_task(tasks, other, task_id, &mut chain, &mut HashSet::new()) {
            chain.push(task_id.to_string());
            return Err(DependencyRefusal::Cycle {
                task: task_id.to_string(),
                chain: chain.join(" → "),
            });
        }
    }
    Ok(())
}

/// Whether following the dependency edges from `from` reaches `target`,
/// collecting the chain of task ids it takes. The visited set ends any
/// cycle the frame already holds, so the walk terminates on damaged
/// records too.
fn reaches_task(
    tasks: &[ChatTask],
    from: &str,
    target: &str,
    chain: &mut Vec<String>,
    visited: &mut HashSet<String>,
) -> bool {
    if !visited.insert(from.to_string()) {
        return false;
    }
    chain.push(from.to_string());
    let Some(record) = tasks.iter().find(|task| task.task_id == from) else {
        // The edge names a task the frame does not hold — refused as
        // unknown before this walk; here it simply reaches nothing.
        chain.pop();
        return false;
    };
    for next in &record.depends_on {
        if next == target {
            return true;
        }
        if reaches_task(tasks, next, target, chain, visited) {
            return true;
        }
    }
    chain.pop();
    false
}

/// The first prerequisite, in the task's own `depends_on` order, whose
/// LATEST record does not show its work passed — the one the wait names,
/// a failed, stopped, running, or revised prerequisite included (失败和停
/// 止显示原因: the wait names the task, and that task's own record shows
/// why). `None` when every prerequisite has passed and the task may be
/// admitted.
///
/// The judgment is by the records as they stand now, never a remembered
/// version (按前置版本重新判断): the pass stands only while the record
/// still shows it at its CURRENT requirements — phase `Passed` with a
/// verdict bound to the record's own revision. A prerequisite whose
/// objective was revised after its pass blocks again until its new work
/// passes. A prerequisite missing from the records counts as unmet
/// (never start on an edge that names nothing).
pub(crate) fn unmet_prerequisite(records: &[ChatTask], depends_on: &[String]) -> Option<String> {
    depends_on
        .iter()
        .find(|id| {
            records
                .iter()
                .find(|task| task.task_id == **id)
                .is_none_or(|task| !work_passed(task))
        })
        .cloned()
}

/// Whether a record shows its work passed at its current requirements:
/// the `Passed` phase with a verdict bound to the record's own revision.
/// The requirements change clears the review at once, so the pair is
/// exactly "the latest version's work passed" — a record revised after
/// its pass stops satisfying its dependents until the new work passes.
fn work_passed(record: &ChatTask) -> bool {
    record.phase == TaskPhase::Passed
        && record.review.as_ref().is_some_and(|review| {
            review.revision == record.revision && matches!(review.verdict, ReviewVerdict::Approve)
        })
}

/// The transition a review result calls when a task's work lands
/// `Passed` (§3.7: 前置通过可以唤醒依赖项; until the review slice, the
/// user's `acceptCheck` is the only pass producer). Every same-root task
/// whose record sits queued on a prerequisite wait is woken to re-judge
/// from the latest records — through the driver table's per-task wake, so
/// a dependent with no parked driver (nothing queued, or a restart that
/// kept only the records) simply stays put and judges at its next
/// admission. Each dependent proceeds at most once: a record already
/// admitted, stopped, or at rest is not a parked waiter, and a later pass
/// of the same prerequisite never restarts it.
pub(crate) fn prerequisite_passed(
    runtime: &Arc<AgentRuntime>,
    root_chat_id: &str,
    prerequisite_task_id: &str,
) {
    let Ok(collection) = runtime.task_collection(root_chat_id) else {
        return;
    };
    let waiters: Vec<String> = collection
        .snapshot()
        .tasks
        .into_iter()
        .filter(|task| {
            task.depends_on
                .iter()
                .any(|edge| edge == prerequisite_task_id)
        })
        .filter(|task| {
            matches!(task.phase, TaskPhase::Waiting)
                && matches!(task.waiting_for, Some(TaskWaitReason::Prerequisite { .. }))
        })
        .map(|task| task.task_id)
        .collect();
    if waiters.is_empty() {
        return;
    }
    let Ok(table) = runtime.task_driver(root_chat_id) else {
        return;
    };
    for task_id in waiters {
        table.wake_waiter(&task_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::Arc;

    use serde_json::json;
    use tokio::sync::Notify;

    use crate::orchestration::driver::TaskTurnRequest;
    use crate::orchestration::model::{TaskAction, TaskStateMachine as _};
    use crate::orchestration::runtime::TaskRunParams;
    use crate::orchestration::store::TaskCollection;
    use crate::test_rpc::{Fixture, ScriptedProvider, ScriptedReply, wait_for_requests};
    use holt_proto::{TaskAccess, TaskSeed, TaskSource};
    use holt_rpc::{RpcReply, RpcService as _};

    const ROOT: &str = "chat-1";
    /// How long "nothing arrives" waits before passing (the driver tests'
    /// bounded absence window).
    const NO_EVENT: std::time::Duration = std::time::Duration::from_millis(300);
    const WAIT: std::time::Duration = std::time::Duration::from_secs(10);
    const WARMUP: &str = "warm the chat cwd";

    fn seed(title: &str) -> TaskSeed {
        TaskSeed {
            title: title.into(),
            source: TaskSource::Root,
            source_revision: 0,
            created_by: TaskCreator::MainAgent,
            managed: true,
            access: TaskAccess::Development,
            objective: format!("{title} objective"),
            criteria: vec!["criteria met".into()],
            depends_on: vec![],
        }
    }

    /// A managed task whose completed run parks it on the user's check —
    /// the shape a pass waits behind.
    fn managed_seed(title: &str) -> TaskSeed {
        seed(title)
    }

    fn task_record(collection: &TaskCollection, task_id: &str) -> holt_proto::ChatTask {
        collection
            .snapshot()
            .tasks
            .into_iter()
            .find(|task| task.task_id == task_id)
            .unwrap_or_else(|| panic!("task {task_id} missing from the collection"))
    }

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
    /// the cwd a task turn follows.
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

    /// How many model requests carried `needle` — the runs a task's ask
    /// produced, counted at the provider.
    fn requests_with(provider: &ScriptedProvider, needle: &str) -> usize {
        provider
            .requests()
            .iter()
            .filter(|request| {
                crate::test_rpc::summarize(&request.messages)
                    .iter()
                    .any(|message| message.contains(needle))
            })
            .count()
    }

    /// Wait until the record satisfies `predicate` — the persisted frame,
    /// not a sleep.
    async fn wait_record(
        collection: &TaskCollection,
        task_id: &str,
        predicate: impl Fn(&holt_proto::ChatTask) -> bool,
    ) -> holt_proto::ChatTask {
        let deadline = std::time::Instant::now() + WAIT;
        loop {
            let record = task_record(collection, task_id);
            if predicate(&record) {
                return record;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "task {task_id} never reached the expected record; it is {record:?}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// The bounded absence window at the provider.
    async fn assert_no_new_requests(provider: &ScriptedProvider, count: usize) {
        let deadline = tokio::time::Instant::now() + NO_EVENT;
        while tokio::time::Instant::now() < deadline {
            assert_eq!(
                provider.requests().len(),
                count,
                "an unexpected model request joined the {count} already seen"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// Accept a finished managed task's check through the real RPC
    /// command — the dispatch the wake rides.
    async fn accept_check(
        engine: &crate::LocalEngine,
        request_id: &str,
        collection: &TaskCollection,
        task_id: &str,
    ) {
        let revision = task_record(collection, task_id).revision;
        engine
            .handle(
                holt_rpc::methods::COMMAND_CHAT_TASK,
                json!({
                    "chatId": ROOT,
                    "requestId": request_id,
                    "kind": "acceptCheck",
                    "taskId": task_id,
                    "targetRevision": revision,
                }),
            )
            .await
            .expect("the acceptCheck command is served");
    }

    // ----------------------------------------------------------------
    // Establishment: the edges a creation may carry.
    // ----------------------------------------------------------------

    /// AC (拒绝跨根和环路, establishment half): a dependency edge must
    /// name a task of this root the creator can see, never the task
    /// itself, never the same task twice, and never a chain that leads
    /// back. Each refusal names its own reason; a user-created task may
    /// wait on an unmanaged discussion where the main agent may not.
    #[test]
    fn orchestration_dependencies_cross_root_self_duplicate_and_cycle_edges_are_refused() {
        let managed = ChatTask::new("root".into(), "managed-1".into(), managed_seed("Managed"));
        let discussion = {
            let mut task = ChatTask::new("root".into(), "discussion-1".into(), seed("Discussion"));
            task.managed = false;
            task.created_by = TaskCreator::User;
            task
        };
        let records = vec![managed, discussion.clone()];

        // A cross-root or made-up id is not a task of this root.
        assert_eq!(
            validate_edges(
                &records,
                "new-task",
                &["other-root-task".into()],
                TaskCreator::User
            ),
            Err(DependencyRefusal::UnknownTarget {
                task: "new-task".into(),
                other: "other-root-task".into(),
            })
        );
        // The task cannot wait on itself.
        assert_eq!(
            validate_edges(
                &records,
                "new-task",
                &["new-task".into()],
                TaskCreator::User
            ),
            Err(DependencyRefusal::SelfDependency {
                task: "new-task".into(),
            })
        );
        // One edge per prerequisite.
        assert_eq!(
            validate_edges(
                &records,
                "new-task",
                &["managed-1".into(), "managed-1".into()],
                TaskCreator::User,
            ),
            Err(DependencyRefusal::DuplicateEdge {
                task: "new-task".into(),
                other: "managed-1".into(),
            })
        );
        // The main agent sees managed material alone; the user may pick
        // any task of the root.
        assert_eq!(
            validate_edges(
                &records,
                "new-task",
                &["discussion-1".into()],
                TaskCreator::MainAgent,
            ),
            Err(DependencyRefusal::TargetNotVisible {
                task: "new-task".into(),
                other: "discussion-1".into(),
            })
        );
        assert_eq!(
            validate_edges(
                &records,
                "new-task",
                &["discussion-1".into()],
                TaskCreator::User,
            ),
            Ok(())
        );
        assert_eq!(
            validate_edges(
                &records,
                "new-task",
                &["managed-1".into()],
                TaskCreator::MainAgent
            ),
            Ok(())
        );

        // A multi-hop cycle: the new task waits on managed-1, whose frame
        // record already waits (through discussion-1) on the new task's
        // id — the chain the walk reports is the loop it found.
        let mut back = ChatTask::new("root".into(), "managed-1".into(), managed_seed("Managed"));
        back.depends_on = vec!["discussion-1".into()];
        let mut relay = discussion.clone();
        relay.depends_on = vec!["new-task".into()];
        let cyclic = vec![back, relay];
        assert_eq!(
            validate_edges(
                &cyclic,
                "new-task",
                &["managed-1".into()],
                TaskCreator::User
            ),
            Err(DependencyRefusal::Cycle {
                task: "new-task".into(),
                chain: "managed-1 → discussion-1 → new-task".into(),
            })
        );

        // A cycle the frame already holds cannot loop the walk: the
        // refusal is the chain, not a hang.
        let mut a = ChatTask::new("root".into(), "a".into(), managed_seed("A"));
        let mut b = ChatTask::new("root".into(), "b".into(), managed_seed("B"));
        a.depends_on = vec!["b".into()];
        b.depends_on = vec!["a".into()];
        assert_eq!(
            validate_edges(&[a, b], "a", &["b".into()], TaskCreator::MainAgent),
            Err(DependencyRefusal::Cycle {
                task: "a".into(),
                chain: "b → a".into(),
            })
        );
    }

    /// The judgment reads each prerequisite's LATEST record (按前置版本重
    /// 新判断): the first unmet prerequisite in the task's own order names
    /// the wait, a pass stands only while the record still shows it at
    /// its current revision, and an objective revised after a pass blocks
    /// again. The source is lineage, not scheduling: a task source never
    /// waits, and a source's stop propagates nothing.
    #[test]
    fn orchestration_dependencies_the_judgment_reads_each_prerequisites_latest_version() {
        fn passed_at(record: &mut ChatTask, revision: u32) {
            record.phase = TaskPhase::Passed;
            record.review = Some(holt_proto::TaskReview {
                revision,
                verdict: holt_proto::ReviewVerdict::Approve,
            });
        }

        let mut a = ChatTask::new("root".into(), "a".into(), managed_seed("A"));
        let mut b = ChatTask::new("root".into(), "b".into(), managed_seed("B"));
        let mut task = ChatTask::new("root".into(), "task".into(), managed_seed("Task"));
        task.source = TaskSource::Task {
            task_id: "a".into(),
        };
        task.depends_on = vec!["a".into(), "b".into()];

        // Neither passed: the wait names the first in the task's order.
        a.phase = TaskPhase::Running;
        b.phase = TaskPhase::Failed;
        let records = vec![a.clone(), b.clone(), task.clone()];
        assert_eq!(
            unmet_prerequisite(&records, &task.depends_on),
            Some("a".into())
        );

        // A passed but b failed: the wait names b — a failure shows its
        // reason through the prerequisite's own record.
        passed_at(&mut a, holt_proto::INITIAL_REVISION);
        let records = vec![a.clone(), b.clone(), task.clone()];
        assert_eq!(
            unmet_prerequisite(&records, &task.depends_on),
            Some("b".into())
        );

        // Both passed at their current revision: admitted.
        passed_at(&mut b, holt_proto::INITIAL_REVISION);
        let records = vec![a.clone(), b.clone(), task.clone()];
        assert_eq!(unmet_prerequisite(&records, &task.depends_on), None);

        // 按前置版本重新判断: a's objective revised after its pass — the
        // requirements changed, the old pass no longer stands, a blocks
        // again until its new work passes.
        a.apply(TaskAction::ReviseObjective {
            objective: "revised objective".into(),
            criteria: vec![],
        })
        .unwrap();
        let records = vec![a.clone(), b.clone(), task.clone()];
        assert_eq!(
            unmet_prerequisite(&records, &task.depends_on),
            Some("a".into())
        );

        // The new work passes at the new revision: admitted again.
        let revised_revision = a.revision;
        passed_at(&mut a, revised_revision);
        let records = vec![a.clone(), b.clone(), task.clone()];
        assert_eq!(unmet_prerequisite(&records, &task.depends_on), None);

        // The source is not a dependency: an edge-free task whose source
        // is another task waits for nothing — however that source stands.
        task.depends_on = Vec::new();
        let mut source = ChatTask::new("root".into(), "a".into(), managed_seed("A"));
        source.phase = TaskPhase::Stopped;
        let records = vec![source, task.clone()];
        assert_eq!(unmet_prerequisite(&records, &task.depends_on), None);
    }

    /// AC (拒绝跨根和环路, store half): the store refuses an
    /// unestablishable edge before anything is written, and a frame
    /// holding an edge the writer could not have committed blocks the
    /// collection with the file kept.
    #[test]
    fn orchestration_dependencies_the_store_refuses_unestablishable_edges_and_a_cyclic_frame_is_damage()
     {
        let dir = tempfile::tempdir().unwrap();
        let collection = TaskCollection::open(dir.path(), ROOT).unwrap();
        let target = collection.create_task(managed_seed("Target"), b"").unwrap();
        let discussion = {
            let mut seed = managed_seed("Discussion");
            seed.created_by = TaskCreator::User;
            seed.managed = false;
            collection.create_task(seed, b"").unwrap()
        };

        // A cross-root or made-up prerequisite keeps the store's
        // unknown-task refusal — nothing registered, frame untouched.
        let error = collection
            .create_task(
                TaskSeed {
                    depends_on: vec!["99999999-9999-9999-9999-999999999999".into()],
                    ..managed_seed("Cross root")
                },
                b"",
            )
            .unwrap_err();
        assert!(
            matches!(
                error,
                crate::orchestration::store::StoreError::UnknownTask(_)
            ),
            "{error}"
        );
        assert_eq!(collection.snapshot().tasks.len(), 2);

        // The main agent cannot wait on a discussion it cannot see; the
        // user can.
        let error = collection
            .create_task(
                TaskSeed {
                    depends_on: vec![discussion.task_id.clone()],
                    ..managed_seed("Invisible")
                },
                b"",
            )
            .unwrap_err();
        assert!(
            matches!(
                error,
                crate::orchestration::store::StoreError::DependencyRefused(
                    DependencyRefusal::TargetNotVisible { .. }
                )
            ),
            "{error}"
        );
        let user_ok = collection
            .create_task(
                TaskSeed {
                    created_by: TaskCreator::User,
                    managed: false,
                    depends_on: vec![discussion.task_id.clone()],
                    ..managed_seed("User visible")
                },
                b"",
            )
            .unwrap();
        assert_eq!(user_ok.depends_on, vec![discussion.task_id.clone()]);
        // The accepted creation landed; the refusals that follow must not
        // move the file past it.
        let before = std::fs::read(
            dir.path()
                .join("orchestration")
                .join(ROOT)
                .join("state.json"),
        )
        .unwrap();

        // A repeated edge is refused whole.
        let error = collection
            .create_task(
                TaskSeed {
                    depends_on: vec![target.task_id.clone(), target.task_id.clone()],
                    ..managed_seed("Duplicated")
                },
                b"",
            )
            .unwrap_err();
        assert!(
            matches!(
                error,
                crate::orchestration::store::StoreError::DependencyRefused(
                    DependencyRefusal::DuplicateEdge { .. }
                )
            ),
            "{error}"
        );
        assert_eq!(collection.snapshot().tasks.len(), 3);
        assert_eq!(
            std::fs::read(
                dir.path()
                    .join("orchestration")
                    .join(ROOT)
                    .join("state.json"),
            )
            .unwrap(),
            before,
            "the refused creation wrote nothing"
        );

        // Reopen holds exactly the accepted edges — the records persist.
        let reopened = TaskCollection::open(dir.path(), ROOT).unwrap();
        let stored = reopened
            .snapshot()
            .tasks
            .into_iter()
            .find(|task| task.task_id == user_ok.task_id)
            .unwrap();
        assert_eq!(stored.depends_on, vec![discussion.task_id.clone()]);

        // A frame whose records carry a cycle the writer could not have
        // committed is damage: the collection refuses, the file stands.
        let cyclic_root = "root-chat-cyclic";
        let mut record_a = ChatTask::new(
            cyclic_root.into(),
            "aaaaaaaa-1111-1111-1111-111111111111".into(),
            managed_seed("A"),
        );
        let mut record_b = ChatTask::new(
            cyclic_root.into(),
            "bbbbbbbb-2222-2222-2222-222222222222".into(),
            managed_seed("B"),
        );
        record_a.depends_on = vec![record_b.task_id.clone()];
        record_b.depends_on = vec![record_a.task_id.clone()];
        let frame = json!({
            "version": 3,
            "tasks": [record_a, record_b],
            "receipts": [],
        });
        let cyclic_dir = dir.path().join("orchestration").join(cyclic_root);
        std::fs::create_dir_all(&cyclic_dir).unwrap();
        let cyclic_path = cyclic_dir.join("state.json");
        std::fs::write(&cyclic_path, serde_json::to_vec_pretty(&frame).unwrap()).unwrap();
        let kept = std::fs::read(&cyclic_path).unwrap();
        let error = TaskCollection::open(dir.path(), cyclic_root).unwrap_err();
        let crate::orchestration::store::StoreError::Corrupt { reason, .. } = &error else {
            panic!("expected Corrupt, got {error}")
        };
        assert!(
            reason.contains("could not have committed"),
            "the refusal names the impossible edge: {reason}"
        );
        assert_eq!(std::fs::read(&cyclic_path).unwrap(), kept);
    }

    // ----------------------------------------------------------------
    // Scheduling: A and B must both pass before C starts.
    // ----------------------------------------------------------------

    /// AC-06 half 1 (A 和 B 都通过才启动 C): C's first turn parks on the
    /// prerequisite wait — no slot, no model request — until BOTH
    /// prerequisites' checks pass; each pass wakes the wait, and the
    /// re-judgment between them re-targets the reason at what still
    /// blocks. The passes ride the real `acceptCheck` dispatch.
    #[tokio::test]
    async fn orchestration_dependencies_a_and_b_must_both_pass_before_c_is_admitted() {
        let fixture = Fixture::new();
        let a_gate = Arc::new(Notify::new());
        let provider = ScriptedProvider::new(vec![ScriptedReply::text("warm answer")])
            .with_chat_script(
                "A's ask",
                vec![ScriptedReply::gated(a_gate.clone(), "a done")],
            )
            .with_chat_script("B's ask", vec![ScriptedReply::text("b done")])
            .with_chat_script("C's ask", vec![ScriptedReply::text("c done")]);
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        warm_chat(&engine, &fixture).await;
        let collection = engine.service.runtime.task_collection(ROOT).unwrap();
        let table = engine.service.runtime.task_driver(ROOT).unwrap();

        let a = collection.create_task(managed_seed("A"), b"").unwrap();
        let b = collection.create_task(managed_seed("B"), b"").unwrap();
        let c = collection
            .create_task(
                TaskSeed {
                    depends_on: vec![a.task_id.clone(), b.task_id.clone()],
                    ..managed_seed("C")
                },
                b"",
            )
            .unwrap();

        // C's first send parks: the record waits on A — the first unmet
        // prerequisite — and the model hears nothing, no slot taken.
        table
            .enqueue_turn(&c.task_id, turn_request(&engine, "C's ask").await)
            .unwrap();
        let parked = wait_record(&collection, &c.task_id, |task| {
            task.waiting_for
                == Some(TaskWaitReason::Prerequisite {
                    task_id: a.task_id.clone(),
                })
        })
        .await;
        assert_eq!(parked.phase, TaskPhase::Waiting, "{parked:?}");
        assert_no_new_requests(&provider, 1).await;
        assert_eq!(table.running_turns(), 0, "the wait holds no slot");

        // A's work passes: the wake re-judges — B still blocks, and the
        // reason moves to B. Still no model request for C.
        table
            .enqueue_turn(&a.task_id, turn_request(&engine, "A's ask").await)
            .unwrap();
        wait_for_requests(&provider, 2).await;
        a_gate.notify_one();
        let mut a_progress = table.subscribe_turns(&a.task_id).unwrap();
        wait_progress(&mut a_progress, 1).await;
        wait_record(&collection, &a.task_id, |task| {
            task.phase == TaskPhase::PendingCheck
        })
        .await;
        accept_check(&engine, "accept-a", &collection, &a.task_id).await;
        wait_record(&collection, &a.task_id, |task| {
            task.phase == TaskPhase::Passed
        })
        .await;
        let re_targeted = wait_record(&collection, &c.task_id, |task| {
            task.waiting_for
                == Some(TaskWaitReason::Prerequisite {
                    task_id: b.task_id.clone(),
                })
        })
        .await;
        assert_eq!(re_targeted.phase, TaskPhase::Waiting, "{re_targeted:?}");
        assert_no_new_requests(&provider, 2).await;

        // B's work passes: the wake admits C — exactly one run of it.
        table
            .enqueue_turn(&b.task_id, turn_request(&engine, "B's ask").await)
            .unwrap();
        wait_for_requests(&provider, 3).await;
        let mut b_progress = table.subscribe_turns(&b.task_id).unwrap();
        wait_progress(&mut b_progress, 1).await;
        wait_record(&collection, &b.task_id, |task| {
            task.phase == TaskPhase::PendingCheck
        })
        .await;
        accept_check(&engine, "accept-b", &collection, &b.task_id).await;
        wait_record(&collection, &b.task_id, |task| {
            task.phase == TaskPhase::Passed
        })
        .await;

        wait_for_requests(&provider, 4).await;
        let admitted = wait_record(&collection, &c.task_id, |task| {
            task.phase == TaskPhase::PendingCheck
        })
        .await;
        assert_eq!(admitted.revision, holt_proto::INITIAL_REVISION);
        let c_request = &provider.requests()[3];
        let summarized = crate::test_rpc::summarize(&c_request.messages);
        assert!(
            summarized.iter().any(|message| message.contains("C's ask")),
            "C's run lost its own ask: {summarized:?}"
        );
        assert_eq!(requests_with(&provider, "C's ask"), 1, "C ran exactly once");
    }

    /// AC-06 half 2 (重复发布 B 不重启 C；来源独立变化不触发取消): once C
    /// has run, a later pass of the same prerequisite wakes nothing — the
    /// wake finds no parked waiter — and the source's own stop mid-run
    /// propagates nothing into C, which proceeds on its prerequisites
    /// alone.
    #[tokio::test]
    async fn orchestration_dependencies_a_republished_prerequisite_and_a_stopped_source_disturb_c_not()
     {
        let fixture = Fixture::new();
        let source_gate = Arc::new(Notify::new());
        let provider = ScriptedProvider::new(vec![
            ScriptedReply::text("warm answer"),
            // The continuation prompt of B's explicit reopen (the
            // re-publish).
            ScriptedReply::text("b done again"),
        ])
        .with_chat_script(
            "source ask",
            vec![ScriptedReply::gated(source_gate.clone(), "source findings")],
        )
        .with_chat_script("A's ask", vec![ScriptedReply::text("a done")])
        .with_chat_script("B's ask", vec![ScriptedReply::text("b done")])
        .with_chat_script("C's ask", vec![ScriptedReply::text("c done")]);
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        warm_chat(&engine, &fixture).await;
        let collection = engine.service.runtime.task_collection(ROOT).unwrap();
        let table = engine.service.runtime.task_driver(ROOT).unwrap();

        // S is C's source — lineage, not a dependency.
        let source = collection.create_task(managed_seed("S"), b"").unwrap();
        let a = collection.create_task(managed_seed("A"), b"").unwrap();
        let b = collection.create_task(managed_seed("B"), b"").unwrap();
        let c = collection
            .create_task(
                TaskSeed {
                    source: TaskSource::Task {
                        task_id: source.task_id.clone(),
                    },
                    source_revision: holt_proto::INITIAL_REVISION,
                    depends_on: vec![a.task_id.clone(), b.task_id.clone()],
                    ..managed_seed("C")
                },
                b"",
            )
            .unwrap();

        // C parks first: its only blockers are the two prerequisites.
        table
            .enqueue_turn(&c.task_id, turn_request(&engine, "C's ask").await)
            .unwrap();
        let parked = wait_record(&collection, &c.task_id, |task| {
            task.waiting_for
                == Some(TaskWaitReason::Prerequisite {
                    task_id: a.task_id.clone(),
                })
        })
        .await;
        assert_eq!(parked.phase, TaskPhase::Waiting, "{parked:?}");

        // The source starts working and is stopped mid-run while C waits:
        // the stop reaches nothing of C.
        table
            .enqueue_turn(&source.task_id, turn_request(&engine, "source ask").await)
            .unwrap();
        wait_for_requests(&provider, 2).await;
        crate::orchestration::lifecycle::stop_task(&engine.service.runtime, ROOT, &source.task_id)
            .await
            .unwrap();
        let stopped_source = wait_record(&collection, &source.task_id, |task| {
            task.phase == TaskPhase::Stopped
        })
        .await;
        assert_eq!(
            task_record(&collection, &c.task_id).phase,
            TaskPhase::Waiting,
            "the source's stop must not move C: {stopped_source:?}"
        );

        // Both prerequisites pass; C runs exactly once.
        for (task, ask) in [(&a, "A's ask"), (&b, "B's ask")] {
            table
                .enqueue_turn(&task.task_id, turn_request(&engine, ask).await)
                .unwrap();
        }
        wait_for_requests(&provider, 4).await;
        let mut a_progress = table.subscribe_turns(&a.task_id).unwrap();
        let mut b_progress = table.subscribe_turns(&b.task_id).unwrap();
        wait_progress(&mut a_progress, 1).await;
        wait_progress(&mut b_progress, 1).await;
        accept_check(&engine, "accept-a", &collection, &a.task_id).await;
        accept_check(&engine, "accept-b", &collection, &b.task_id).await;
        wait_record(&collection, &a.task_id, |task| {
            task.phase == TaskPhase::Passed
        })
        .await;
        wait_record(&collection, &b.task_id, |task| {
            task.phase == TaskPhase::Passed
        })
        .await;
        wait_for_requests(&provider, 5).await;
        wait_record(&collection, &c.task_id, |task| {
            task.phase == TaskPhase::PendingCheck
        })
        .await;

        // B is re-published — the user reopens it, its new work passes
        // again: C is not a parked waiter any more and is never
        // restarted.
        crate::orchestration::lifecycle::continue_task(
            &engine.service.runtime,
            ROOT,
            &b.task_id,
            turn_request(&engine, "B's reopen").await.params,
        )
        .await
        .unwrap();
        wait_for_requests(&provider, 6).await;
        let mut b_progress = table.subscribe_turns(&b.task_id).unwrap();
        wait_progress(&mut b_progress, 2).await;
        wait_record(&collection, &b.task_id, |task| {
            task.phase == TaskPhase::PendingCheck
        })
        .await;
        accept_check(&engine, "accept-b-again", &collection, &b.task_id).await;
        wait_record(&collection, &b.task_id, |task| {
            task.phase == TaskPhase::Passed
        })
        .await;
        assert_no_new_requests(&provider, 6).await;
        assert_eq!(
            requests_with(&provider, "C's ask"),
            1,
            "the republished prerequisite must not restart C"
        );
    }

    /// AC (前置失败不取消其他工作，等待不阻塞无关任务): a prerequisite's
    /// failure leaves the dependent parked with the reason naming it, no
    /// recursive cancellation, no slot held — and an unrelated task runs
    /// to completion behind the same root limit while the dependent
    /// waits.
    #[tokio::test]
    async fn orchestration_dependencies_a_failed_prerequisite_names_the_reason_and_blocks_nothing_else()
     {
        let fixture = Fixture::new();
        let d_gate = Arc::new(Notify::new());
        let provider = ScriptedProvider::new(vec![
            ScriptedReply::text("warm answer"),
            // The continuation prompt of A's explicit reopen.
            ScriptedReply::text("a redone"),
        ])
        .with_chat_script(
            "A's ask",
            vec![ScriptedReply::Failed("the provider refused".into())],
        )
        .with_chat_script(
            "D's ask",
            vec![ScriptedReply::gated(d_gate.clone(), "d done")],
        );
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        warm_chat(&engine, &fixture).await;
        let collection = engine.service.runtime.task_collection(ROOT).unwrap();
        let table = engine.service.runtime.task_driver(ROOT).unwrap();

        let a = collection.create_task(managed_seed("A"), b"").unwrap();
        let c = collection
            .create_task(
                TaskSeed {
                    depends_on: vec![a.task_id.clone()],
                    ..managed_seed("C")
                },
                b"",
            )
            .unwrap();
        let d = collection.create_task(managed_seed("D"), b"").unwrap();

        // C parks on A; D — unrelated — runs while C holds no slot.
        table
            .enqueue_turn(&c.task_id, turn_request(&engine, "C's ask").await)
            .unwrap();
        wait_record(&collection, &c.task_id, |task| task.waiting_for.is_some()).await;
        table
            .enqueue_turn(&d.task_id, turn_request(&engine, "D's ask").await)
            .unwrap();
        wait_for_requests(&provider, 2).await;
        assert_eq!(
            task_record(&collection, &c.task_id).phase,
            TaskPhase::Waiting,
            "C must stay parked"
        );
        assert_eq!(
            table.running_turns(),
            1,
            "the parked wait holds no slot; only D runs (its gated turn holds the slot)"
        );

        // A fails: nothing cancels C, whose wait keeps naming A — the
        // prerequisite's own record carries the reason.
        table
            .enqueue_turn(&a.task_id, turn_request(&engine, "A's ask").await)
            .unwrap();
        let mut a_progress = table.subscribe_turns(&a.task_id).unwrap();
        wait_for_requests(&provider, 3).await;
        wait_progress(&mut a_progress, 1).await;
        let failed = wait_record(&collection, &a.task_id, |task| {
            task.phase == TaskPhase::Failed
        })
        .await;
        let reason = match &failed.outcome {
            Some(holt_proto::TaskOutcome::Failed { reason, .. }) => reason.clone(),
            other => panic!("expected a failed outcome, got {other:?}"),
        };
        assert!(
            reason.contains("the provider refused"),
            "the failure keeps its reason: {failed:?}"
        );
        let still = wait_record(&collection, &c.task_id, |task| {
            task.waiting_for
                == Some(TaskWaitReason::Prerequisite {
                    task_id: a.task_id.clone(),
                })
        })
        .await;
        assert_eq!(still.phase, TaskPhase::Waiting, "{still:?}");
        assert_no_new_requests(&provider, 3).await;

        // The user's stop of the parked C lands while nothing runs: the
        // record stops honestly (the withdrawal is the record), the
        // parked driver unwinds, and no revival follows.
        let stopped =
            crate::orchestration::lifecycle::stop_task(&engine.service.runtime, ROOT, &c.task_id)
                .await
                .unwrap();
        assert_eq!(stopped.phase, TaskPhase::Stopped, "{stopped:?}");
        let mut c_progress = table.subscribe_turns(&c.task_id).unwrap();
        wait_progress(&mut c_progress, 1).await;

        // A is reopened and its next work passes: C stays stopped — a
        // stopped task is not a parked waiter, and a pass wakes nothing.
        crate::orchestration::lifecycle::continue_task(
            &engine.service.runtime,
            ROOT,
            &a.task_id,
            turn_request(&engine, "A again").await.params,
        )
        .await
        .unwrap();
        wait_for_requests(&provider, 4).await;
        wait_record(&collection, &a.task_id, |task| {
            task.phase == TaskPhase::PendingCheck
        })
        .await;
        accept_check(&engine, "accept-a", &collection, &a.task_id).await;
        wait_record(&collection, &a.task_id, |task| {
            task.phase == TaskPhase::Passed
        })
        .await;
        assert_no_new_requests(&provider, 4).await;
        assert_eq!(
            task_record(&collection, &c.task_id).phase,
            TaskPhase::Stopped,
            "a pass must not revive a stopped dependent"
        );

        // D completed while everything above happened — the wait never
        // blocked unrelated work.
        d_gate.notify_one();
        wait_record(&collection, &d.task_id, |task| {
            task.phase == TaskPhase::PendingCheck
        })
        .await;
    }

    /// A send on a task at its check queues a rework (Reworking) with the
    /// supplement's drain turn behind it; if a prerequisite stands unmet
    /// at that moment, the drain parks naming the prerequisite instead of
    /// being dropped — the old shape left the record stuck at Reworking
    /// (continue refuses a non-rest phase) and the supplement never
    /// reached a run. The prerequisite's next pass runs the queued
    /// rework with the supplement in its prompt.
    #[tokio::test]
    async fn orchestration_dependencies_a_queued_rework_parks_on_its_prerequisites_instead_of_being_dropped()
     {
        let fixture = Fixture::new();
        let provider = ScriptedProvider::new(vec![
            ScriptedReply::text("warm answer"),
            // The continuation prompt of A's explicit reopen.
            ScriptedReply::text("a done again"),
            // C's rework drain turn: the supplement framing no chat
            // script matches.
            ScriptedReply::text("c revised"),
        ])
        .with_chat_script("A's ask", vec![ScriptedReply::text("a done")])
        .with_chat_script("C's ask", vec![ScriptedReply::text("c done")]);
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        warm_chat(&engine, &fixture).await;
        let collection = engine.service.runtime.task_collection(ROOT).unwrap();
        let table = engine.service.runtime.task_driver(ROOT).unwrap();

        let a = collection.create_task(managed_seed("A"), b"").unwrap();
        let c = collection
            .create_task(
                TaskSeed {
                    depends_on: vec![a.task_id.clone()],
                    ..managed_seed("C")
                },
                b"",
            )
            .unwrap();

        // A passes once; C is admitted and runs to its check.
        table
            .enqueue_turn(&c.task_id, turn_request(&engine, "C's ask").await)
            .unwrap();
        wait_record(&collection, &c.task_id, |task| {
            task.waiting_for
                == Some(TaskWaitReason::Prerequisite {
                    task_id: a.task_id.clone(),
                })
        })
        .await;
        table
            .enqueue_turn(&a.task_id, turn_request(&engine, "A's ask").await)
            .unwrap();
        wait_for_requests(&provider, 2).await;
        wait_record(&collection, &a.task_id, |task| {
            task.phase == TaskPhase::PendingCheck
        })
        .await;
        accept_check(&engine, "accept-a", &collection, &a.task_id).await;
        wait_record(&collection, &a.task_id, |task| {
            task.phase == TaskPhase::Passed
        })
        .await;
        wait_for_requests(&provider, 3).await;
        wait_record(&collection, &c.task_id, |task| {
            task.phase == TaskPhase::PendingCheck
        })
        .await;

        // A is reopened: its record leaves Passed, and C's requirement is
        // unmet again.
        crate::orchestration::lifecycle::continue_task(
            &engine.service.runtime,
            ROOT,
            &a.task_id,
            turn_request(&engine, "A's reopen").await.params,
        )
        .await
        .unwrap();
        wait_for_requests(&provider, 4).await;
        let reopened = wait_record(&collection, &a.task_id, |task| {
            task.phase == TaskPhase::PendingCheck
        })
        .await;
        assert_ne!(reopened.phase, TaskPhase::Passed, "{reopened:?}");

        // The user's "keep revising" on C at its check — the send
        // command's own primitives and order: the supplement is
        // delivered, the rework is queued (SendRework), and the drain
        // turn rides behind it.
        let input_id = uuid::Uuid::new_v4().to_string();
        collection
            .write_input_payload(&c.task_id, &input_id, "also cover tones")
            .unwrap();
        collection
            .deliver_input("send-c-1", &c.task_id, &input_id, "also cover tones")
            .unwrap();
        collection
            .apply_task_action(&c.task_id, TaskAction::SendRework)
            .unwrap();
        assert_eq!(
            task_record(&collection, &c.task_id).phase,
            TaskPhase::Reworking
        );
        table
            .enqueue_inbox_turn(&c.task_id, turn_request(&engine, "unused").await.params)
            .unwrap();

        // The drain parks on the prerequisite instead of being dropped:
        // the record names A, and the model hears nothing.
        let parked = wait_record(&collection, &c.task_id, |task| {
            task.waiting_for
                == Some(TaskWaitReason::Prerequisite {
                    task_id: a.task_id.clone(),
                })
        })
        .await;
        assert_eq!(parked.phase, TaskPhase::Waiting, "{parked:?}");
        assert_no_new_requests(&provider, 4).await;

        // A passes again: the wake runs the queued rework with the
        // supplement in its prompt, and C settles at its check again.
        accept_check(&engine, "accept-a-2", &collection, &a.task_id).await;
        wait_record(&collection, &a.task_id, |task| {
            task.phase == TaskPhase::Passed
        })
        .await;
        wait_for_requests(&provider, 5).await;
        let rework_request = &provider.requests()[4];
        let summarized = crate::test_rpc::summarize(&rework_request.messages);
        assert!(
            summarized
                .iter()
                .any(|message| message.contains("also cover tones")),
            "the queued rework lost its supplement: {summarized:?}"
        );
        wait_record(&collection, &c.task_id, |task| {
            task.phase == TaskPhase::PendingCheck
        })
        .await;
        assert_eq!(
            requests_with(&provider, "also cover tones"),
            1,
            "the supplement rode exactly one run — drained once, never re-delivered"
        );
    }

    /// 应用重开不自动复活: the quit path tears the parked drivers down
    /// and the records keep their waits — a waiting record stays waiting
    /// with its prerequisite reason through the reopen's recovery, and a
    /// later pass of the prerequisite reaches no parked driver and
    /// revives nothing.
    #[tokio::test]
    async fn orchestration_dependencies_a_reopen_keeps_the_waits_and_revives_nothing() {
        let fixture = Fixture::new();
        let provider = ScriptedProvider::new(vec![ScriptedReply::text("warm answer")])
            .with_chat_script("A's ask", vec![ScriptedReply::text("a done")]);
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        warm_chat(&engine, &fixture).await;
        let collection = engine.service.runtime.task_collection(ROOT).unwrap();
        let table = engine.service.runtime.task_driver(ROOT).unwrap();

        let a = collection.create_task(managed_seed("A"), b"").unwrap();
        let c = collection
            .create_task(
                TaskSeed {
                    depends_on: vec![a.task_id.clone()],
                    ..managed_seed("C")
                },
                b"",
            )
            .unwrap();

        // C parks on A; A's own work finishes to its check while C waits.
        table
            .enqueue_turn(&c.task_id, turn_request(&engine, "C's ask").await)
            .unwrap();
        let parked = wait_record(&collection, &c.task_id, |task| {
            task.waiting_for
                == Some(TaskWaitReason::Prerequisite {
                    task_id: a.task_id.clone(),
                })
        })
        .await;
        table
            .enqueue_turn(&a.task_id, turn_request(&engine, "A's ask").await)
            .unwrap();
        wait_for_requests(&provider, 2).await;
        wait_record(&collection, &a.task_id, |task| {
            task.phase == TaskPhase::PendingCheck
        })
        .await;
        assert_no_new_requests(&provider, 2).await;

        // The quit path: every driver is stopped, the documents stand.
        // What a restart reads is the records.
        table.stop_all();
        let reopened = TaskCollection::open(fixture.data_dir.path(), ROOT).unwrap();
        assert_eq!(reopened.snapshot().tasks, collection.snapshot().tasks);
        // The reopen's recovery: a queued prerequisite wait is preserved
        // untouched — nothing resumes on its own.
        crate::orchestration::lifecycle::recover_on_open(&reopened);
        let recovered = reopened
            .snapshot()
            .tasks
            .into_iter()
            .find(|task| task.task_id == c.task_id)
            .unwrap();
        assert_eq!(recovered, parked, "the wait must survive the reopen");

        // The check passes after the quit: the wake finds no parked
        // driver — the wake is in-memory only — and C stays waiting.
        accept_check(&engine, "accept-a", &collection, &a.task_id).await;
        wait_record(&collection, &a.task_id, |task| {
            task.phase == TaskPhase::Passed
        })
        .await;
        assert_no_new_requests(&provider, 2).await;
        let after = collection
            .snapshot()
            .tasks
            .into_iter()
            .find(|task| task.task_id == c.task_id)
            .unwrap();
        assert_eq!(after.phase, TaskPhase::Waiting, "{after:?}");
        assert_eq!(after.waiting_for, parked.waiting_for, "{after:?}");
    }
}
