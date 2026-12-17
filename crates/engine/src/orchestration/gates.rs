//! A task run's waits on the user that outlive its turn
//! (dynamic-orchestration task 21, §3.3 pt 5 — REQ-02/04/08; AC-02,
//! AC-04, AC-09): the question it asked. The approval a run waits on
//! lives inside its turn ([`super::driver`]'s `UserWait`, the gate in
//! [`crate::gate`]); a question is asked, the turn ends, and the task
//! parks on its card with its slots given back — the answer is delivered
//! to the task's own inbox, never the root chat's queue, and only an
//! answer to the card it is waiting on resumes it.
//!
//! The two cards live apart: settling a question knows nothing of
//! approvals, a verdict knows nothing of questions, and a stop retires
//! whichever is open.

use std::sync::Arc;

use holt_proto::{TaskPhase, TaskWaitReason};

use super::runtime::{TaskRunParams, idle_task_chat, pending_question};
use super::store::DeliveryReceipt;
use crate::agent::AgentRuntime;

/// The task's record, for the checks an answer makes.
fn record(
    runtime: &AgentRuntime,
    root_chat_id: &str,
    task_id: &str,
) -> Result<holt_proto::ChatTask, String> {
    runtime
        .task_collection(root_chat_id)
        .map_err(|error| error.to_string())?
        .snapshot()
        .tasks
        .into_iter()
        .find(|task| task.task_id == task_id)
        .ok_or_else(|| format!("task {task_id} is not registered in this collection"))
}

/// Whether the task is parked on exactly this question.
fn waiting_on(task: &holt_proto::ChatTask, card_id: &str) -> bool {
    task.phase == TaskPhase::Waiting
        && matches!(
            &task.waiting_for,
            Some(TaskWaitReason::Question { card_id: waiting }) if waiting == card_id
        )
}

/// Answer a task's question (task 21). The card settles on the task's own
/// documents — checked and stamped under one transcript lock, so two
/// answers cannot both settle it — and the answer is delivered to the
/// task's inbox as its next input. A task not parked on that card refuses
/// before anything is stamped: a stale answer (the task was stopped, or
/// moved on) consumes nothing. A delivery that fails puts the card back to
/// pending, so the answer can be retried.
pub(crate) async fn answer_question(
    runtime: &Arc<AgentRuntime>,
    root_chat_id: &str,
    task_id: &str,
    card_id: &str,
    answers: Vec<String>,
    params: TaskRunParams,
    request_id: &str,
) -> Result<(DeliveryReceipt, Vec<(String, String)>), String> {
    if !waiting_on(&record(runtime, root_chat_id, task_id)?, card_id) {
        return Err(format!(
            "the task is not waiting on question {card_id}; the answer reached no run"
        ));
    }
    let chat = idle_task_chat(runtime, root_chat_id, task_id)?;
    let pairs = crate::tools::ask_user::settle_question(&chat, card_id, answers)?;
    let notice = crate::tools::ask_user::question_answer_notice(&pairs);
    let receipt = match super::inbox::deliver_supplement(
        runtime,
        root_chat_id,
        task_id,
        request_id,
        &notice,
        params,
    )
    .await
    {
        Ok(receipt) => receipt,
        Err(error) => {
            // The answer did not go out: the card asks again.
            crate::tools::ask_user::unsettle_question(&chat, card_id);
            return Err(error);
        }
    };
    Ok((receipt, pairs))
}

/// Retire every question the task still has open — a stop, or any end of
/// the run that is not an answer. The model reads the unanswered card next
/// time; the user is offered nothing stale to answer.
pub(crate) fn retire_questions(runtime: &AgentRuntime, root_chat_id: &str, task_id: &str) {
    let Ok(chat) = idle_task_chat(runtime, root_chat_id, task_id) else {
        return;
    };
    if pending_question(&chat).is_some() {
        crate::tools::ask_user::supersede_question_cards(&chat);
    }
}
