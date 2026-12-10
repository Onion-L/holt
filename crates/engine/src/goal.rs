//! Goal mode (ADR-goal-mode-verified-loop-at-turn-settle): a chat-scoped objective the queue driver loops on.
//!
//! Goal state and its pending work share the per-chat queue record. The verifier is one model
//! pass that runs after a settled Turn's card frame is on its way (after
//! `clear_final_signal`, inside the same driver iteration, so the
//! continuation it may enqueue can never race the next admission). The
//! verdict is judged from evidence — the History tail's tool calls and
//! results plus the Turn's frozen change set — never from the model's own
//! plans. A `CONTINUE` verdict enqueues an ordinary, visible queue item
//! flagged `goalContinuation`; deleting that item pauses the goal, and
//! `ClearGoal`/pausing sweeps every flagged row. `MAX_ITERATIONS` is the
//! primary backstop; the no-progress counter (a Succeeded Turn with no tool
//! call and no change set) is the secondary one.

use std::sync::Arc;

use chrono::Utc;
use holt_core::agent::types::AgentMessage;
use holt_proto::{
    Chat, ChatGoalState, GOAL_BLOCK_HEADER, GoalActivityPhase, GoalEvent, GoalRoundKind,
    GoalStatus, GoalStep, PendingMessage, RunRequest, TurnChangeSet,
};
use holt_rpc::{RpcError, RpcErrorCode, RpcReply};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::EngineService;
use crate::agent::ChatRuntime;
use crate::queue::{GoalQueueChange, GoalRecord, Queue};

/// The objective's length cap; longer objectives belong in the
/// conversation itself.
pub(crate) const MAX_GOAL_CHARS: usize = 4000;
/// Hard cap on enqueued continuations — the primary anti-spin backstop.
pub(crate) const MAX_ITERATIONS: u32 = 20;
/// Consecutive Succeeded Turns with no tool call and no change set before
/// the loop pauses itself.
pub(crate) const MAX_NO_PROGRESS: u32 = 3;
/// Consecutive verifier failures (provider error or garbled verdict) before
/// the loop pauses itself.
pub(crate) const MAX_EVAL_FAILURES: u32 = 3;
/// Wall-clock cap on one verification pass, start to verdict. Transport
/// retries ride inside it, and exceeding it counts as one evaluation
/// failure: the HTTP layer has no total timeout, the pass runs inline in
/// the queue driver's iteration, and Stop cannot reach its token — without
/// this a hung stream would stall the chat's queue until the user paused
/// the goal by hand.
const GOAL_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
/// Byte cap on the History tail the verifier reads.
const EVIDENCE_TAIL_BYTES: usize = 6000;
/// Byte cap on one tool result's excerpt inside the evidence tail.
const TOOL_RESULT_BYTES: usize = 500;
/// How many change-set files the summary lists before "and N more".
const CHANGE_SET_LISTED: usize = 20;

/// The settled Turn's outcome, as the goal loop cares about it.
pub(crate) enum SettledTurn {
    Succeeded,
    Failed,
    Interrupted,
}

/// The verifier's one-line verdict (the prompt's reply protocol).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GoalVerdict {
    Complete(String),
    Continue(String),
    Blocked(String),
}

/// The verifier's full reply: the verdict line plus the card-facing state
/// it maintains — the goal's short name and the current step list. Both are
/// optional: a reply without them leaves the card as it was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GoalCheckReport {
    pub(crate) verdict: GoalVerdict,
    pub(crate) name: Option<String>,
    pub(crate) steps: Vec<GoalStep>,
}

/// The card-facing caps: the name is a few words, the plan a handful of
/// short steps.
const MAX_GOAL_NAME_CHARS: usize = 60;
pub(crate) const MAX_GOAL_STEPS: usize = 7;
const MAX_STEP_CHARS: usize = 80;

/// Strict first-line parse, mirroring `gate::parse_review_reply`: anything
/// else is no verdict at all — the caller counts it as an evaluation
/// failure, never as a fabricated `Continue`.
pub(crate) fn parse_verdict(reply: &str) -> Option<GoalVerdict> {
    let first = reply.trim().lines().next().unwrap_or_default().trim();
    for (prefix, build) in [
        (
            "COMPLETE",
            GoalVerdict::Complete as fn(String) -> GoalVerdict,
        ),
        ("CONTINUE", GoalVerdict::Continue),
        ("BLOCKED", GoalVerdict::Blocked),
    ] {
        if let Some(rest) = first.strip_prefix(prefix) {
            // The keyword must end the word: "CONTINUED" is not a verdict.
            let rest = rest.trim_start();
            if !rest.is_empty() && !rest.starts_with(':') {
                continue;
            }
            let reason = rest.trim_start_matches(':').trim();
            // COMPLETE is the verdict that ends the loop and clears the
            // objective: it must cite its evidence. A bare COMPLETE is no
            // verdict at all — the caller counts an evaluation failure.
            if reason.is_empty() && prefix == "COMPLETE" {
                return None;
            }
            return Some(build(if reason.is_empty() {
                "no reason given".to_string()
            } else {
                // The reason lands in the chat as a one-line status row.
                reason.chars().take(200).collect()
            }));
        }
    }
    None
}

/// Parse the verifier's reply: the strict first-line verdict, then the
/// card-facing extras — a `NAME:` line and markdown task-list step lines
/// (`- [x] done` / `- [ ] pending`). The extras are lenient on purpose:
/// they paint the card, so a sloppy line is skipped, never fatal.
pub(crate) fn parse_check_report(reply: &str) -> Option<GoalCheckReport> {
    let verdict = parse_verdict(reply)?;
    let mut name = None;
    let mut steps = Vec::new();
    for line in reply.lines().skip(1) {
        let line = line.trim();
        if name.is_none()
            && let Some(rest) = line.strip_prefix("NAME:")
        {
            let cleaned = rest.trim();
            if !cleaned.is_empty() {
                name = Some(cleaned.chars().take(MAX_GOAL_NAME_CHARS).collect());
            }
            continue;
        }
        if line == "STEPS:" {
            continue;
        }
        let Some(body) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) else {
            continue;
        };
        let (done, text) = if let Some(text) = body.strip_prefix("[x]") {
            (true, text)
        } else if let Some(text) = body.strip_prefix("[X]") {
            (true, text)
        } else if let Some(text) = body.strip_prefix("[ ]") {
            (false, text)
        } else {
            continue;
        };
        let text = text.trim();
        if !text.is_empty() && steps.len() < MAX_GOAL_STEPS {
            steps.push(GoalStep {
                text: text.chars().take(MAX_STEP_CHARS).collect(),
                done,
            });
        }
    }
    Some(GoalCheckReport {
        verdict,
        name,
        steps,
    })
}

/// Fold the verifier's card-facing state into the row: a fresh name or step
/// list REPLACES the old one; an absent one leaves it — a flaky reply must
/// not wipe the plan.
fn apply_card_state(goal: &mut ChatGoalState, name: Option<String>, steps: Vec<GoalStep>) {
    if let Some(name) = name {
        goal.name = Some(name);
    }
    if !steps.is_empty() {
        goal.steps = steps;
    }
}

fn verifier_system_prompt(cwd: &str) -> String {
    format!(
        "You are the goal verifier for a coding agent working in {cwd}. \
Judge whether the goal below is met using ONLY concrete evidence from the \
work so far: files changed, commands run, their outputs, test results. \
Plans, intentions, and todo lists are not progress. \
The FIRST line of your reply is exactly one of:\n\
COMPLETE: <the decisive evidence in a few words> — the goal is verifiably met.\n\
CONTINUE: <the single most important missing piece> — work remains.\n\
BLOCKED: <the reason> — the goal cannot be met (missing access, \
contradictory requirements, or outside the agent's ability).\n\
Keep whatever follows the colon to ONE short line — it lands in the chat \
as a status row, never a paragraph.\n\
On a CONTINUE or BLOCKED verdict, two blocks follow the first line:\n\
NAME: <a short name for the goal, two to six words>\n\
STEPS:\n\
- [x] <a step the evidence shows finished>\n\
- [ ] <a step that remains>\n\
Three to seven steps, short imperative phrases. The list mirrors the \
CURRENT state: carry the shown steps forward, flipping one to [x] only on \
concrete evidence."
    )
}

/// The card state the verifier maintains: its own previous name and step
/// list ride the prompt, so it carries them forward instead of reinventing
/// the plan on every pass.
fn card_state_prompt(goal: &ChatGoalState) -> String {
    if goal.name.is_none() && goal.steps.is_empty() {
        return String::new();
    }
    let mut block = String::from(
        "The goal card currently shows (keep the name stable; bring the steps up to date):\n",
    );
    if let Some(name) = &goal.name {
        block.push_str(&format!("NAME: {name}\n"));
    }
    if !goal.steps.is_empty() {
        block.push_str("STEPS:\n");
        for step in &goal.steps {
            block.push_str(&format!(
                "- [{}] {}\n",
                if step.done { "x" } else { " " },
                step.text
            ));
        }
    }
    block
}

/// The continuation's prompt (ADR-goal-mode-verified-loop-at-turn-settle). The objective is spelled out in
/// the History once — the arming Turn's message — so a continuation points
/// back at it; after a compaction may have folded that message into a
/// summary (`restate`), the next one carries it verbatim again. A resume
/// never replays the pre-pause verdict: the user may have changed the
/// workspace or the direction since, so the model re-checks first.
pub(crate) fn continuation_prompt(
    text: &str,
    round: GoalRoundKind,
    reason: &str,
    restate: bool,
) -> String {
    let head = if restate {
        format!("Work toward this goal:\n\n{text}\n\n")
    } else {
        "Keep working toward the goal stated earlier in this conversation.\n\n".to_string()
    };
    let body = match round {
        GoalRoundKind::Resume => "The user paused this goal and has now resumed it. If they \
gave new direction in the meantime, follow it. Re-check the current state \
before acting — re-read the relevant files and re-run checks rather than \
trusting earlier context. If the goal already holds, say so and stop."
            .to_string(),
        GoalRoundKind::Retry => "The last verification pass failed before reaching a verdict. \
Continue, judging your own progress by concrete evidence — files changed, \
commands run, test results — not by plans or intentions."
            .to_string(),
        GoalRoundKind::Continue(_) => format!(
            "The verifier's last check found the goal not yet met: {reason}\n\n\
Continue. Judge your own progress by concrete evidence — files changed, \
commands run, test results — not by plans or intentions."
        ),
    };
    format!("{head}{body}")
}

/// When the chat's History was last compacted (epoch millis): the newest
/// compaction summary it carries — matched by message type, never by text.
/// The History is the persisted model record, so this survives restarts.
fn latest_compaction_at(chat: &ChatRuntime) -> Option<i64> {
    chat.history
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter_map(|message| match message {
            AgentMessage::Custom(custom) if custom.role == "compactionSummary" => {
                custom.value.get("timestamp").and_then(|at| at.as_i64())
            }
            _ => None,
        })
        .max()
}

/// The evidence the verifier judges: the History tail (the model-facing
/// record — tool results live here, not in the Transcript), formatted
/// newest-last and capped from the front.
fn evidence_tail(chat: &ChatRuntime) -> String {
    let history = chat.history.read().unwrap_or_else(|e| e.into_inner());
    let mut lines: Vec<String> = Vec::new();
    let mut bytes = 0usize;
    for message in history.iter().rev() {
        let line = match message {
            AgentMessage::User(user) => {
                let text = match &user.content {
                    holt_core::ai::types::UserContent::Text(text) => text.clone(),
                    holt_core::ai::types::UserContent::Blocks(blocks) => blocks
                        .iter()
                        .filter_map(|block| match block {
                            holt_core::ai::types::BlockContent::Text(text) => {
                                Some(text.text.as_str())
                            }
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join(" "),
                };
                format!("User: {}", truncate(&text, 800))
            }
            AgentMessage::Assistant(assistant) => assistant
                .content
                .iter()
                .filter_map(|part| match part {
                    holt_core::ai::types::AssistantContent::Text(text) => {
                        Some(format!("Assistant: {}", truncate(&text.text, 800)))
                    }
                    holt_core::ai::types::AssistantContent::ToolCall(call) => Some(format!(
                        "Tool call: {} {}",
                        call.name,
                        truncate(
                            &serde_json::to_string(&call.arguments).unwrap_or_default(),
                            200,
                        )
                    )),
                    holt_core::ai::types::AssistantContent::Thinking(_) => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
            AgentMessage::ToolResult(result) => {
                let text = result
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        holt_core::ai::types::BlockContent::Text(text) => Some(text.text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                format!(
                    "Tool result{} ({}): {}",
                    if result.is_error { " ERROR" } else { "" },
                    result.tool_name,
                    truncate(&text, TOOL_RESULT_BYTES)
                )
            }
            AgentMessage::Custom(_) => continue,
        };
        if line.is_empty() {
            continue;
        }
        bytes += line.len();
        if bytes > EVIDENCE_TAIL_BYTES {
            break;
        }
        lines.push(line);
    }
    lines.reverse();
    lines.join("\n")
}

/// The Turn's frozen change set as one bounded paragraph — the workspace
/// evidence no conversation text can fake.
fn change_set_summary(change_set: Option<&TurnChangeSet>) -> String {
    let Some(change_set) = change_set else {
        return "Workspace changes this turn: unknown (no change set captured).".into();
    };
    if change_set.files.is_empty() {
        return "Workspace changes this turn: none.".into();
    }
    let listed = change_set
        .files
        .iter()
        .take(CHANGE_SET_LISTED)
        .map(|file| format!("{} (+{}/-{})", file.path, file.additions, file.deletions))
        .collect::<Vec<_>>()
        .join(", ");
    let rest = change_set.files.len().saturating_sub(CHANGE_SET_LISTED);
    format!(
        "Workspace changes this turn: {}{}{}",
        listed,
        if rest > 0 {
            format!(", and {rest} more")
        } else {
            String::new()
        },
        if change_set.truncated {
            " (truncated)"
        } else {
            ""
        }
    )
}

/// Whether the settled Turn called any tool — the no-progress counter's
/// activity test, over the History slice since the last user message.
fn turn_called_tools(chat: &ChatRuntime) -> bool {
    let history = chat.history.read().unwrap_or_else(|e| e.into_inner());
    history
        .iter()
        .rev()
        .take_while(|message| !matches!(message, AgentMessage::User(_)))
        .any(|message| match message {
            AgentMessage::Assistant(assistant) => assistant
                .content
                .iter()
                .any(|part| matches!(part, holt_core::ai::types::AssistantContent::ToolCall(_))),
            AgentMessage::ToolResult(_) => true,
            _ => false,
        })
}

fn truncate(text: &str, cap: usize) -> String {
    if text.len() <= cap {
        return text.to_string();
    }
    let mut end = cap;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateGoal {
    chat_id: String,
    text: String,
    message_id: Option<String>,
    request: Option<RunRequest>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PauseGoal {
    chat_id: String,
    paused: bool,
    request: Option<RunRequest>,
    expected_generation: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClearGoal {
    chat_id: String,
    expected_generation: Option<String>,
}

fn objective(text: &str) -> Result<String, RpcError> {
    let text = text.trim();
    if text.is_empty() {
        return Err(RpcError::BadParams("goal text must not be empty".into()));
    }
    if text.chars().count() > MAX_GOAL_CHARS {
        return Err(RpcError::BadParams(format!(
            "goal text is over the {MAX_GOAL_CHARS}-character cap"
        )));
    }
    Ok(text.to_string())
}

fn new_generation() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn new_goal(text: String) -> ChatGoalState {
    ChatGoalState {
        text,
        generation: Some(new_generation()),
        name: None,
        steps: Vec::new(),
        status: GoalStatus::Paused,
        iteration: 0,
        no_progress: 0,
        eval_failures: 0,
        started_at: Utc::now(),
        last_reason: None,
        objective_stated_at: None,
    }
}

fn check_unpaused(queue: &Queue) -> Result<(), RpcError> {
    if queue.paused() {
        return Err(RpcError::Coded {
            code: RpcErrorCode::QueuePaused,
            message: "The message queue is paused. Continue it before starting the goal.".into(),
        });
    }
    Ok(())
}

fn check_eligible(row: &Chat) -> Result<(), RpcError> {
    if row.plan_mode.is_some() {
        return Err(RpcError::BadParams(
            "the chat is in Plan Mode — exit it first (/plan)".into(),
        ));
    }
    if row.provider_mode {
        return Err(RpcError::BadParams(
            "the chat is in Provider Mode — exit it first".into(),
        ));
    }
    if row.routine_run.is_some() {
        return Err(RpcError::BadParams(
            "a routine run cannot carry a goal".into(),
        ));
    }
    Ok(())
}

fn captured_request(row: &Chat) -> Option<RunRequest> {
    Some(EngineService::queued_run_request(
        row.config.as_ref()?,
        "",
        row.cwd.clone()?,
    ))
}

fn save_run_seed(mut request: RunRequest) -> RunRequest {
    request.prompt.clear();
    request.attachments.clear();
    request.workflow_requested = false;
    request
}

fn run_request(
    primary: Option<RunRequest>,
    fallback: Option<RunRequest>,
) -> Result<RunRequest, RpcError> {
    primary.or(fallback).ok_or_else(|| {
        RpcError::Failed("the chat has no captured model settings or working directory".into())
    })
}

fn record_for(queue: &Queue, row: &Chat) -> GoalRecord {
    queue.goal_record().cloned().unwrap_or_else(|| GoalRecord {
        state: row.goal.clone(),
        ..GoalRecord::default()
    })
}

fn check_generation(record: &GoalRecord, expected: Option<&str>) -> Result<(), RpcError> {
    if let Some(expected) = expected
        && record
            .state
            .as_ref()
            .and_then(|goal| goal.generation.as_deref())
            != Some(expected)
    {
        return Err(RpcError::Failed(
            "the goal changed while this action was pending".into(),
        ));
    }
    Ok(())
}

/// Serialize the engine operation with admission and mode changes. On
/// success the queue publishes only committed work, and the registry then
/// projects that same generation to WatchChats.
fn with_record<R>(
    service: &EngineService,
    chat: &ChatRuntime,
    operation: impl FnOnce(&mut Queue, &Chat) -> Result<R, RpcError>,
) -> Result<R, RpcError> {
    let (result, changed) = {
        let mut queue = chat.queue.lock().unwrap_or_else(|error| error.into_inner());
        if chat.is_removed() {
            return Err(RpcError::Failed("chat was deleted".into()));
        }
        let mut chats = service
            .runtime
            .chats
            .write()
            .unwrap_or_else(|error| error.into_inner());
        let row = chats
            .iter_mut()
            .find(|row| row.id == chat.chat_id)
            .ok_or_else(|| RpcError::BadParams("unknown chat".into()))?;
        let result = operation(&mut queue, row);
        let changed = queue.goal_record().is_some() && row.goal.as_ref() != queue.goal();
        if changed {
            row.goal = queue.goal().cloned();
        }
        (result, changed)
    };
    if changed {
        service.runtime.publish_chats();
    }
    result
}

fn chat_for(service: &EngineService, id: &str) -> Result<Arc<ChatRuntime>, RpcError> {
    if !crate::store::id_is_path_safe(id) {
        return Err(RpcError::BadParams("invalid chatId".into()));
    }
    Ok(service.runtime.chat(id))
}

impl EngineService {
    pub(crate) fn create_goal(&self, params: serde_json::Value) -> Result<RpcReply, RpcError> {
        let params: CreateGoal = holt_rpc::parse_params(params)?;
        let text = objective(&params.text)?;
        let id = params.message_id.unwrap_or_else(new_generation);
        if !crate::store::id_is_path_safe(&id) {
            return Err(RpcError::BadParams("invalid messageId".into()));
        }
        let chat = chat_for(self, &params.chat_id)?;
        let (goal, enqueued) = with_record(self, &chat, |queue, row| {
            let mut record = record_for(queue, row);
            if record.creation_ids.contains(&id) {
                return Ok((record.state, false));
            }
            check_unpaused(queue)?;
            check_eligible(row)?;
            if record.state.is_some() {
                return Err(RpcError::BadParams("the chat already has a goal".into()));
            }
            if queue.goal_waiting() {
                return Err(RpcError::Failed(
                    "wait for the previous goal round to finish".into(),
                ));
            }
            let mut goal = new_goal(text);
            let mut request = run_request(params.request, captured_request(row))?;
            let opening = format!("{}\n\n{GOAL_BLOCK_HEADER}", goal.text);
            // A Slash send may already carry comment and reference
            // trailers. Preserve only text after this exact opening.
            if !request
                .prompt
                .strip_prefix(&opening)
                .is_some_and(|trailer| trailer.is_empty() || trailer.starts_with("\n\n"))
            {
                request.prompt = opening;
            }
            record.run_seed = Some(save_run_seed(request.clone()));
            goal.status = GoalStatus::Active;
            goal.objective_stated_at = Some(Utc::now().timestamp_millis());
            let work = Queue::goal_work(
                request,
                id.clone(),
                goal.generation.clone().expect("new goal has a generation"),
                None,
                String::new(),
            );
            record.creation_ids.insert(id);
            record.state = Some(goal.clone());
            queue.commit_goal(record, Some(work), GoalQueueChange::Replace)?;
            Ok((Some(goal), true))
        })?;
        if enqueued {
            self.kick_queue(chat);
        }
        match goal {
            Some(goal) => RpcReply::value(&goal),
            None => RpcReply::value(&serde_json::json!({ "goal": null })),
        }
    }

    pub(crate) fn clear_goal(&self, params: serde_json::Value) -> Result<RpcReply, RpcError> {
        let params: ClearGoal = holt_rpc::parse_params(params)?;
        let chat = chat_for(self, &params.chat_id)?;
        with_record(self, &chat, |queue, row| {
            let mut record = record_for(queue, row);
            check_generation(&record, params.expected_generation.as_deref())?;
            if record.state.take().is_some() {
                record.run_seed = None;
                queue.commit_goal(record, None, GoalQueueChange::Stop)?;
                stop_goal_work(&chat);
            }
            Ok(())
        })?;
        RpcReply::value(&serde_json::json!({ "cleared": true }))
    }

    pub(crate) fn set_goal_paused(&self, params: serde_json::Value) -> Result<RpcReply, RpcError> {
        let params: PauseGoal = holt_rpc::parse_params(params)?;
        let chat = chat_for(self, &params.chat_id)?;
        let goal = with_record(self, &chat, |queue, row| {
            if !params.paused {
                check_unpaused(queue)?;
                if queue.goal_waiting() {
                    return Err(RpcError::Failed(
                        "wait for the previous goal round to finish".into(),
                    ));
                }
            }
            let mut record = record_for(queue, row);
            check_generation(&record, params.expected_generation.as_deref())?;
            let mut goal = record.state.take().ok_or_else(no_goal)?;
            if params.paused {
                goal.status = GoalStatus::Paused;
                goal.generation = Some(new_generation());
                record.state = Some(goal.clone());
                queue.commit_goal(record, None, GoalQueueChange::Stop)?;
                stop_goal_work(&chat);
            } else if goal.status != GoalStatus::Active {
                check_eligible(row)?;
                goal.generation = Some(new_generation());
                goal.iteration = 0;
                goal.no_progress = 0;
                goal.eval_failures = 0;
                goal.status = GoalStatus::Active;
                let request = run_request(
                    captured_request(row),
                    params.request.or_else(|| record.run_seed.clone()),
                )?;
                let request_seed = save_run_seed(request.clone());
                let work = continuation_work(
                    &chat,
                    &mut goal,
                    request,
                    GoalRoundKind::Resume,
                    String::new(),
                );
                record.run_seed = Some(request_seed);
                record.state = Some(goal.clone());
                queue.commit_goal(record, Some(work), GoalQueueChange::Replace)?;
            }
            Ok(Some(goal))
        })?;
        if !params.paused {
            self.kick_queue(chat);
        }
        RpcReply::value(&goal)
    }
}

fn no_goal() -> RpcError {
    RpcError::BadParams("the chat has no goal".into())
}

fn stop_goal_work(chat: &ChatRuntime) {
    cancel_check(chat);
    chat.cancel_turn();
}

/// A goal lifecycle row in the Transcript (ADR-history-is-a-separate-persisted-record housekeeping: for the
/// reader, never the model — the continuation prompt carries what the model
/// needs).
fn notice(service: &EngineService, chat: &ChatRuntime, event: GoalEvent, message: String) {
    crate::decode::push_system_part(
        chat,
        &service.engine_info.device_id,
        format!("goal-{}", uuid::Uuid::new_v4()),
        holt_doc::parts::MessagePart::Notice {
            id: "n0".into(),
            message,
            // The transition as data: readers style the row from it.
            goal: Some(event),
        },
    );
}

/// The end-of-loop status segment: rounds, wall time, and the gross tokens
/// the goal burned since it was armed. Turns, verifier passes, and
/// compactions all book to the same chat ledger, so a timestamp filter
/// catches the whole arc — and this runs after settle flushed the Turn's
/// own batch.
fn goal_stats(chat: &ChatRuntime, goal: &ChatGoalState) -> String {
    let mut parts = Vec::new();
    match goal.iteration {
        0 => {}
        1 => parts.push("1 round".into()),
        n => parts.push(format!("{n} rounds")),
    }
    parts.push(format_duration(
        (Utc::now() - goal.started_at).num_seconds().max(0),
    ));
    let since = goal.started_at.timestamp_millis();
    let tokens = crate::usage::load_records(&chat.data_dir, &chat.chat_id)
        .map(|records| {
            records
                .iter()
                .filter(|record| record.timestamp >= since)
                .map(|record| record.gross())
                .sum::<u64>()
        })
        .unwrap_or(0);
    parts.push(format!("{} tokens", compact_tokens(tokens)));
    parts.join(" · ")
}

/// Wall time as `12 min` / `3 h 5 min` — a status row never needs finer.
fn format_duration(secs: i64) -> String {
    let mins = secs / 60;
    if mins < 1 {
        return "under a minute".to_string();
    }
    if mins < 60 {
        return format!("{mins} min");
    }
    let (hours, rest) = (mins / 60, mins % 60);
    if rest == 0 {
        format!("{hours} h")
    } else {
        format!("{hours} h {rest} min")
    }
}

/// The UI tile's compact count, mirrored engine-side (`45.2k`, `1.1M`).
fn compact_tokens(tokens: u64) -> String {
    const SUFFIXES: [&str; 3] = ["k", "M", "B"];
    if tokens < 1_000 {
        return tokens.to_string();
    }
    // Step the suffix up where the mantissa's own rounding would carry
    // (`999_950` prints as `1000.0k`, so it reads `1M` instead).
    let carries = |suffix: u32| 1000u64.pow(suffix + 1) - 5 * 10u64.pow(3 * suffix - 2);
    let mut suffix = 1u32;
    while (suffix as usize) < SUFFIXES.len() && tokens >= carries(suffix) {
        suffix += 1;
    }
    let value = format!("{:.1}", tokens as f64 / 1000f64.powi(suffix as i32));
    let value = value.trim_end_matches('0').trim_end_matches('.');
    format!("{value}{}", SUFFIXES[suffix as usize - 1])
}

/// Cancel the in-flight verifier pass, if any. The pass resolves to "no
/// verdict" — every cancel source has already changed the goal state it
/// would have written.
pub(crate) fn cancel_check(chat: &ChatRuntime) {
    if let Some(token) = chat
        .goal_check_cancel
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
    {
        token.cancel();
    }
}

/// Which execution target verifies goals for a chat (REQ-41): the
/// goal settings' explicit target when set (legacy `model_id` reads
/// back as a Holt target), else the chat's own current target — an
/// Antigravity chat's verifier inherits its instance and model rather
/// than forcing a Holt provider.
pub(crate) fn verifier_target(
    service: &EngineService,
    config: &holt_proto::ChatConfig,
) -> holt_proto::ExecutionTarget {
    service
        .goal_settings
        .get()
        .effective_target()
        .unwrap_or_else(|| config.execution_target())
}

enum VerifierTransport {
    Holt {
        model: Box<holt_core::ai::types::Model>,
        api_key: String,
        cwd: String,
    },
    Antigravity {
        target: holt_proto::ExecutionTarget,
        cwd: String,
    },
}

/// The verifier's transport: the configured verifier target first (the
/// ADR-goal-mode-verified-loop-at-turn-settle follow-up — a separate judge, ideally on another provider so
/// the loop's blind spots are not the judge's too), else the chat's own
/// target resolved fresh from the row's captured config. A configured
/// *Holt* model that no longer resolves — or whose provider lost its
/// key — falls back to the chat's own: the loop never stalls on
/// settings drift. An external target never falls back to Holt.
async fn check_transport(
    service: &EngineService,
    chat_id: &str,
) -> Result<VerifierTransport, String> {
    let (config, cwd) = {
        let chats = service
            .runtime
            .chats
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let row = chats
            .iter()
            .find(|row| row.id == chat_id)
            .ok_or_else(|| "unknown chat".to_string())?;
        let config = row
            .config
            .clone()
            .ok_or_else(|| "the chat has no captured model settings".to_string())?;
        let cwd = row
            .cwd
            .clone()
            .ok_or_else(|| "the chat has no working directory".to_string())?;
        (config, cwd)
    };

    // A configured Holt verifier (legacy model_id or explicit target)
    // wins when it still resolves, exactly as before.
    let settings_target = service.goal_settings.get().effective_target();
    if let Some(target) = &settings_target
        && target.agent.is_holt()
        && let Some(provider) = target.provider.as_ref()
        && let Some(qualified) = target.qualified_model_id()
        && let (Ok(model), Some(api_key)) = service
            .providers
            .model_with_key(provider.as_str(), &qualified)
            .await
    {
        return Ok(VerifierTransport::Holt {
            model: Box::new(model),
            api_key,
            cwd,
        });
    }

    // Fallback after a failed configured-Holt attempt is the *chat's*
    // target, never the settings target that just failed to resolve
    // (the loop must not stall on settings drift). An external
    // settings target, or no settings target at all, resolves through
    // `verifier_target` (settings wins, else the chat's own target).
    let target = match &settings_target {
        Some(target) if target.agent.is_holt() => config.execution_target(),
        _ => verifier_target(service, &config),
    };
    match &target.agent {
        holt_proto::AgentRef::Antigravity { .. } => {
            Ok(VerifierTransport::Antigravity { target, cwd })
        }
        holt_proto::AgentRef::Holt => {
            let provider = target
                .provider
                .clone()
                .ok_or_else(|| "chat has no Holt provider (external Agent target)".to_string())?;
            // A verifier — like the chat's own model below — takes its
            // endpoint and its key from one version of the pair.
            let (model, api_key) = service
                .providers
                .model_with_key(provider.as_str(), &target.model)
                .await;
            let model = model.map_err(|error| error.to_string())?;
            let api_key =
                api_key.ok_or_else(|| format!("provider {provider} is not configured"))?;
            Ok(VerifierTransport::Holt {
                model: Box::new(model),
                api_key,
                cwd,
            })
        }
    }
}

/// The partial message the newest non-terminal event carries — the best
/// usage snapshot a cut-short pass has (terminal events carry the full
/// message; `run_check` books those on the completed path instead).
fn partial_message(
    event: &holt_core::ai::types::AssistantMessageEvent,
) -> Option<&holt_core::ai::types::AssistantMessage> {
    use holt_core::ai::types::AssistantMessageEvent as Event;
    Some(match event {
        Event::Start { partial }
        | Event::TextStart { partial, .. }
        | Event::TextDelta { partial, .. }
        | Event::TextEnd { partial, .. }
        | Event::ThinkingStart { partial, .. }
        | Event::ThinkingDelta { partial, .. }
        | Event::ThinkingEnd { partial, .. }
        | Event::ToolcallStart { partial, .. }
        | Event::ToolcallDelta { partial, .. }
        | Event::ToolcallEnd { partial, .. } => partial,
        Event::Done { .. } | Event::Error { .. } => return None,
    })
}

/// Book what a cancelled or timed-out pass had already burned, if anything:
/// a snapshot with no tokens at all would only add noise to the ledger.
fn book_burned_usage(
    chat: &Arc<ChatRuntime>,
    partial: &std::sync::Mutex<Option<holt_core::ai::types::AssistantMessage>>,
) {
    let Some(message) = partial.lock().unwrap_or_else(|e| e.into_inner()).take() else {
        return;
    };
    let usage = &message.usage;
    if usage.input + usage.output + usage.cache_read + usage.cache_write == 0 {
        return;
    }
    crate::usage::record_goal_check(chat, &message);
}

/// The external verifier leg: resolve instance + runtime, then one
/// disposable completion. Any failure is a verifier failure for the
/// loop's existing consecutive-failure accounting — never a Holt
/// fallback (REQ-41).
async fn external_verifier_text(
    service: &EngineService,
    target: &holt_proto::ExecutionTarget,
    system_appendix: &str,
    prompt: &str,
    cancel: &CancellationToken,
) -> Result<String, String> {
    let instance_id = target
        .agent
        .instance_id()
        .ok_or_else(|| "verifier target has no instance".to_string())?
        .to_string();
    let record = {
        let store = service
            .agent_instances
            .read()
            .unwrap_or_else(|e| e.into_inner());
        store
            .validate_for_execution(&instance_id)
            .map_err(|e| e.to_string())?
            .clone()
    };
    crate::antigravity::catalog::validate_model(&record, &target.model)?;
    let stored_key =
        crate::agents::reveal_api_key(&service.providers.credentials, &instance_id).await;
    let env = crate::antigravity::profile::child_env(
        &service.data_dir,
        &record,
        stored_key.as_deref(),
        &std::env::vars().collect(),
    );
    let lease = service
        .antigravity_runtime
        .select(&record, env.clone())
        .await
        .map_err(|e| e.to_string())?;
    let profile_dir = crate::agents::profile_dir(&service.data_dir, &instance_id);
    crate::antigravity::completion::complete_text(
        &lease,
        &env,
        &profile_dir,
        Some(&target.model),
        Some(
            target
                .reasoning
                .unwrap_or(holt_proto::ReasoningLevel::Minimal),
        ),
        Some(system_appendix),
        prompt,
        cancel,
    )
    .await
}

/// One verification pass: a single completion, no tools, bounded tokens,
/// silent provider retries (the auto-review pass's shape). The reply is
/// booked to the chat's ledger immediately — the Turn's batch settled
/// before this ran, so the capture buffer would strand the record — and a
/// cancelled or timed-out pass books whatever its newest partial burned.
async fn run_check(
    service: &EngineService,
    chat: &Arc<ChatRuntime>,
    goal: &ChatGoalState,
    change_set: Option<&TurnChangeSet>,
    cancel: &CancellationToken,
) -> Result<GoalCheckReport, String> {
    let transport = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err("cancelled".into()),
        transport = check_transport(service, &chat.chat_id) => transport?,
    };
    let evidence = evidence_tail(chat);
    let card_state = card_state_prompt(goal);
    let prompt = format!(
        "Goal:\n{}\n\n{}\n\n{}Work so far (newest last):\n{}",
        goal.text,
        change_set_summary(change_set),
        if card_state.is_empty() {
            String::new()
        } else {
            format!("{card_state}\n")
        },
        if evidence.is_empty() {
            "(nothing yet)".to_string()
        } else {
            evidence
        }
    );
    // External verifier: a disposable Antigravity session completes the
    // same prompt; the strict verdict parser gates its reply exactly as
    // the Holt transport's (the base prompt never relaxes COMPLETE).
    let (model, api_key, cwd) = match transport {
        VerifierTransport::Antigravity { target, cwd } => {
            let system_prompt = verifier_system_prompt(&cwd);
            let text = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err("cancelled".into()),
                _ = tokio::time::sleep(GOAL_CHECK_TIMEOUT) => {
                    return Err(format!(
                        "the verifier did not answer within {} seconds",
                        GOAL_CHECK_TIMEOUT.as_secs()
                    ));
                }
                result = external_verifier_text(service, &target, &system_prompt, &prompt, cancel) => result?,
            };
            return parse_check_report(&text)
                .ok_or_else(|| format!("garbled verdict: {}", truncate(&text, 200)));
        }
        VerifierTransport::Holt {
            model,
            api_key,
            cwd,
        } => (model, api_key, cwd),
    };
    let mut options = holt_core::ai::types::SimpleStreamOptions::default();
    // The judge doesn't solve, it checks: pin the lowest reasoning level
    // (pi maps Minimal to each provider's floor) and leave headroom for the
    // verdict plus the card's name/steps block beside whatever minimal
    // thinking the level emits — a tight cap let reasoning eat the whole
    // budget and garble the reply.
    options.base.max_tokens = Some(3072);
    options.reasoning = Some(holt_core::ai::types::ThinkingLevel::Minimal);
    options.base.base.api_key = Some(api_key);
    options.base.base.signal = Some(cancel.clone());
    options.base.base.max_retries = Some(crate::agent::PROVIDER_MAX_RETRIES);
    let context = holt_core::ai::types::Context {
        system_prompt: Some(verifier_system_prompt(&cwd)),
        messages: vec![holt_core::ai::types::Message::User(
            holt_core::ai::types::UserMessage {
                role: holt_core::ai::types::RoleUser,
                content: holt_core::ai::types::UserContent::Text(prompt),
                timestamp: 0,
            },
        )],
        tools: None,
    };
    let stream_fn = service
        .runtime
        .stream_fn
        .clone()
        .unwrap_or_else(crate::stream::default_stream_fn);
    let stream = stream_fn(&model, &context, Some(&options))
        .map_err(|error| format!("the verifier could not start: {error}"))?;
    // The newest partial rides in a shared slot so a cancelled or timed-out
    // pass can still book the tokens it burned — the full usage only
    // exists on a completed reply.
    let partial = std::sync::Mutex::new(None);
    let consume = async {
        while let Some(event) = stream.next().await {
            if event.is_terminal() {
                break;
            }
            *partial.lock().unwrap_or_else(|e| e.into_inner()) = partial_message(&event).cloned();
        }
        stream.result().await
    };
    let response = tokio::select! {
        response = consume => response,
        _ = cancel.cancelled() => {
            book_burned_usage(chat, &partial);
            return Err("cancelled".into());
        }
        _ = tokio::time::sleep(GOAL_CHECK_TIMEOUT) => {
            book_burned_usage(chat, &partial);
            return Err(format!(
                "the verifier did not answer within {} seconds",
                GOAL_CHECK_TIMEOUT.as_secs()
            ));
        }
    };
    crate::usage::record_goal_check(chat, &response);
    let text = response
        .content
        .iter()
        .filter_map(|part| match part {
            holt_core::ai::types::AssistantContent::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    parse_check_report(&text).ok_or_else(|| format!("garbled verdict: {}", truncate(&text, 200)))
}

/// Build the loop's next visible queue row from the current generation.
fn continuation_work(
    chat: &ChatRuntime,
    goal: &mut ChatGoalState,
    mut request: RunRequest,
    round: GoalRoundKind,
    reason: String,
) -> PendingMessage {
    // A pause can sweep the prompt that held the previous statement
    // before it reached History. Resume brings an explicit objective.
    let restate = round == GoalRoundKind::Resume
        || goal
            .objective_stated_at
            .is_none_or(|stated_at| latest_compaction_at(chat).is_some_and(|at| at >= stated_at));
    request.prompt = continuation_prompt(&goal.text, round, &reason, restate);
    if restate {
        goal.objective_stated_at = Some(Utc::now().timestamp_millis());
    }
    Queue::goal_work(
        request,
        new_generation(),
        goal.generation
            .clone()
            .expect("active goal has a generation"),
        Some(round),
        reason,
    )
}

fn current_goal<'a>(queue: &'a Queue, generation: &str) -> Option<&'a ChatGoalState> {
    queue.goal().filter(|goal| {
        goal.status == GoalStatus::Active && goal.generation.as_deref() == Some(generation)
    })
}

fn pause(goal: &mut ChatGoalState) {
    goal.status = GoalStatus::Paused;
    goal.generation = Some(new_generation());
}

fn end_failed_turn(
    service: &EngineService,
    chat: &ChatRuntime,
    generation: &str,
    status: GoalEvent,
    message: String,
) {
    let changed = with_record(service, chat, |queue, row| {
        let Some(goal) = current_goal(queue, generation) else {
            return Ok(false);
        };
        let mut record = record_for(queue, row);
        if status == GoalEvent::Cleared {
            record.state = None;
            record.run_seed = None;
        } else {
            let mut goal = goal.clone();
            pause(&mut goal);
            record.state = Some(goal);
        }
        queue.commit_goal(record, None, GoalQueueChange::Replace)?;
        Ok(true)
    });
    match changed {
        Ok(true) => notice(service, chat, status, message),
        Ok(false) => {}
        Err(error) => goal_persistence_failed(service, chat, generation, &error),
    }
}

/// Compute the activity carried by the queue's settlement frame. A real,
/// durable success may enter the verifier; every other Goal outcome stops
/// before the existing pause/clear reconciliation runs.
pub(crate) fn settlement_phase(
    chat: &ChatRuntime,
    queue: &Queue,
    generation: &str,
    outcome: Option<&SettledTurn>,
    finish_success: bool,
) -> Option<GoalActivityPhase> {
    if finish_success && matches!(outcome, Some(SettledTurn::Succeeded)) {
        successful_turn_phase(chat, queue, generation)
    } else {
        Some(GoalActivityPhase::Stopping)
    }
}

/// The activity a successful Turn must carry before its queue settlement
/// becomes visible. Pending work and questions take precedence over a new
/// verifier pass.
fn successful_turn_phase(
    chat: &ChatRuntime,
    queue: &Queue,
    generation: &str,
) -> Option<GoalActivityPhase> {
    current_goal(queue, generation)?;
    if chat.is_removed() {
        return None;
    }
    if crate::tools::ask_user::has_pending_question(chat) {
        Some(GoalActivityPhase::AwaitingAnswer)
    } else if queue.pending_goal(generation) {
        Some(GoalActivityPhase::Queued)
    } else {
        Some(GoalActivityPhase::Checking)
    }
}

/// Register the verifier while the driver owns the queue's settle. The
/// verifier may first wait for the final change-set frame, but already
/// carries its generation and cancellation token during that wait.
pub(crate) fn prepare_verifier(
    chat: &ChatRuntime,
    queue: &mut Queue,
    generation: &str,
    message_id: &str,
) -> Option<(ChatGoalState, CancellationToken)> {
    let goal = current_goal(queue, generation)?.clone();
    match successful_turn_phase(chat, queue, generation)? {
        GoalActivityPhase::AwaitingAnswer => {
            queue.await_goal_answer(generation);
            queue.driver_phase(message_id, None);
            return None;
        }
        GoalActivityPhase::Queued => {
            queue.driver_phase(message_id, None);
            return None;
        }
        GoalActivityPhase::Checking => {}
        _ => return None,
    }
    let token = chat
        .goal_check_cancel
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(CancellationToken::new)
        .clone();
    queue.check_goal(message_id);
    Some((goal, token))
}

/// The driver holds its iteration until the verifier completes. Every
/// return is checked under the queue lock again before it can change the
/// goal, queue more work, or post a verdict.
pub(crate) async fn after_turn_settled(
    service: &EngineService,
    chat: &Arc<ChatRuntime>,
    generation: Option<&str>,
    message_id: &str,
    outcome: SettledTurn,
    change_set: Option<&TurnChangeSet>,
) {
    let Some(generation) = generation else { return };
    let paused_reason = match outcome {
        SettledTurn::Interrupted => Some("the turn was interrupted"),
        SettledTurn::Failed => Some("the last turn failed"),
        SettledTurn::Succeeded => None,
    };
    if let Some(reason) = paused_reason {
        end_failed_turn(
            service,
            chat,
            generation,
            GoalEvent::Paused,
            format!("Goal paused — {reason}. Resume with /goal resume."),
        );
        return;
    }

    let (goal, token) = {
        let mut queue = chat.queue.lock().unwrap_or_else(|error| error.into_inner());
        let Some(check) = prepare_verifier(chat, &mut queue, generation, message_id) else {
            return;
        };
        check
    };
    let report = run_check(service, chat, &goal, change_set, &token).await;
    if !token.is_cancelled() {
        let progressed =
            turn_called_tools(chat) || change_set.is_some_and(|set| !set.files.is_empty());
        apply_verifier_report(service, chat, generation, report, progressed);
    }
}

fn apply_verifier_report(
    service: &EngineService,
    chat: &ChatRuntime,
    generation: &str,
    report: Result<GoalCheckReport, String>,
    progressed: bool,
) {
    let applied = with_record(service, chat, |queue, row| {
        let Some(mut goal) = current_goal(queue, generation).cloned() else {
            return Ok(None);
        };
        let mut record = record_for(queue, row);
        let mut event = None;
        let mut continuation = None;
        match report {
            Ok(GoalCheckReport {
                verdict: GoalVerdict::Complete(_),
                ..
            }) => {
                let stats = goal_stats(chat, &goal);
                record.state = None;
                record.run_seed = None;
                queue.commit_goal(record, None, GoalQueueChange::Replace)?;
                return Ok(Some((
                    GoalEvent::Achieved,
                    format!("Goal achieved · {stats}"),
                )));
            }
            Ok(GoalCheckReport {
                verdict,
                name,
                steps,
            }) => {
                goal.eval_failures = 0;
                apply_card_state(&mut goal, name, steps);
                match verdict {
                    GoalVerdict::Blocked(reason) => {
                        let stats = goal_stats(chat, &goal);
                        goal.status = GoalStatus::Blocked;
                        goal.last_reason = Some(reason.clone());
                        event = Some((
                            GoalEvent::Blocked,
                            format!("Goal blocked · {stats} — {reason}"),
                        ));
                    }
                    GoalVerdict::Continue(reason) => {
                        goal.last_reason = Some(reason.clone());
                        goal.no_progress = if progressed { 0 } else { goal.no_progress + 1 };
                        let cap = if goal.no_progress >= MAX_NO_PROGRESS {
                            Some(format!(
                                "no progress in {MAX_NO_PROGRESS} turns (no tool calls, no workspace changes)"
                            ))
                        } else if goal.iteration >= MAX_ITERATIONS {
                            Some(format!("reached the {MAX_ITERATIONS}-iteration cap"))
                        } else {
                            None
                        };
                        if let Some(cap) = cap {
                            let stats = goal_stats(chat, &goal);
                            pause(&mut goal);
                            event = Some((
                                GoalEvent::Paused,
                                format!("Goal paused · {stats} — {cap}. Resume with /goal resume."),
                            ));
                        } else {
                            continuation =
                                Some((GoalRoundKind::Continue(goal.iteration + 1), reason));
                        }
                    }
                    GoalVerdict::Complete(_) => unreachable!("completion clears the record above"),
                }
            }
            Err(error) => {
                goal.eval_failures += 1;
                goal.last_reason = Some(error.clone());
                if goal.eval_failures >= MAX_EVAL_FAILURES {
                    let stats = goal_stats(chat, &goal);
                    pause(&mut goal);
                    event = Some((
                        GoalEvent::Paused,
                        format!(
                            "Goal paused · {stats} — the verifier failed {MAX_EVAL_FAILURES} times ({error}). Resume with /goal resume."
                        ),
                    ));
                } else {
                    continuation = Some((GoalRoundKind::Retry, String::new()));
                }
            }
        }
        let mut work = None;
        if let Some((round, reason)) = continuation
            && !queue.pending_goal(generation)
        {
            let request = check_unpaused(queue)
                .and_then(|()| run_request(captured_request(row), record.run_seed.clone()));
            match request {
                Ok(request) => {
                    if matches!(round, GoalRoundKind::Continue(_)) {
                        goal.iteration += 1;
                    }
                    work = Some(continuation_work(chat, &mut goal, request, round, reason));
                }
                Err(error) => {
                    pause(&mut goal);
                    event = Some((
                        GoalEvent::Paused,
                        format!(
                            "Goal paused — the loop's next step could not be queued ({error}). Resume with /goal resume."
                        ),
                    ));
                }
            }
        }
        let change = if goal.status == GoalStatus::Active {
            GoalQueueChange::Keep
        } else {
            GoalQueueChange::Replace
        };
        record.state = Some(goal);
        queue.commit_goal(record, work, change)?;
        Ok(event)
    });
    match applied {
        Ok(Some((event, message))) => notice(service, chat, event, message),
        Ok(None) => {}
        Err(error) => goal_persistence_failed(service, chat, generation, &error),
    }
}

fn goal_persistence_failed(
    service: &EngineService,
    chat: &ChatRuntime,
    generation: &str,
    error: &RpcError,
) {
    tracing::warn!(target: "holt::goal", %error, "could not save settled goal");
    // A verifier/Turn that already ended cannot keep Active while its
    // write is retried. Disk recovery checks for the missing work again.
    let _ = with_record(service, chat, |queue, _| {
        if current_goal(queue, generation).is_some() {
            queue.pause_goal_after_save_failure(error.to_string());
        }
        Ok(())
    });
}

pub(crate) fn after_admission_failure(
    service: &EngineService,
    chat: &ChatRuntime,
    generation: Option<&str>,
    error: &str,
) {
    if let Some(generation) = generation {
        end_failed_turn(
            service,
            chat,
            generation,
            GoalEvent::Cleared,
            format!("Goal cleared — the turn could not start: {error}"),
        );
    }
}

pub(crate) fn refresh_projection(service: &EngineService, chat: &ChatRuntime) {
    let _ = with_record(service, chat, |_, _| Ok(()));
}

pub(crate) fn after_goal_work_deleted(service: &EngineService, chat: &ChatRuntime) {
    refresh_projection(service, chat);
    notice(
        service,
        chat,
        GoalEvent::Paused,
        "Goal paused — its queued work was deleted. Resume with /goal resume.".into(),
    );
}

pub(crate) fn after_question_dismissed(service: &EngineService, chat: &ChatRuntime) {
    let changed = with_record(service, chat, |queue, row| {
        let Some(mut goal) = queue.goal().cloned() else {
            return Ok(());
        };
        let Some(generation) = goal.generation.as_deref() else {
            return Ok(());
        };
        if goal.status == GoalStatus::Active
            && queue.is_awaiting_goal_answer(generation)
            && !queue.pending_goal(generation)
            && !crate::tools::ask_user::has_pending_question(chat)
        {
            let mut record = record_for(queue, row);
            pause(&mut goal);
            record.state = Some(goal);
            if let Err(error) = queue.commit_goal(record, None, GoalQueueChange::Replace) {
                queue.pause_goal_after_save_failure(error.to_string());
                return Err(error);
            }
        }
        Ok(())
    });
    if let Err(error) = changed {
        tracing::warn!(target: "holt::goal", %error, "could not settle a dismissed goal question");
    }
}

/// Project the queue's goal record, falling back to a pre-generation
/// registry row only on upgrade. No legacy work is eligible to restart.
pub(crate) fn reconcile_on_boot(data_dir: &std::path::Path, chats: &mut [Chat]) -> bool {
    let mut changed = false;
    for row in chats.iter_mut() {
        let mut queue = Queue::load(data_dir, &row.id);
        let goal = queue.reconcile_goal(row.goal.clone());
        changed |= goal != row.goal;
        row.goal = goal;
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn goal_engine() -> (tempfile::TempDir, crate::LocalEngine) {
        let data = tempfile::tempdir().unwrap();
        let row: Chat = serde_json::from_value(serde_json::json!({
            "id": "goal-chat", "deviceId": "test-device", "archived": false,
            "createdAt": "2026-10-10T00:00:00Z"
        }))
        .unwrap();
        crate::store::persist_chats(data.path(), &[row]).unwrap();
        let engine = crate::LocalEngine::assemble(&crate::EngineConfig {
            data_dir: data.path().to_path_buf(),
            personal_skills_dir: None,
            stream_fn: None,
            search_backend_resolver: None,
            clock: None,
            exec_shell: None,
        })
        .unwrap();
        (data, engine)
    }

    fn goal_request(data: &tempfile::TempDir) -> RunRequest {
        RunRequest {
            prompt: String::new(),
            agent: holt_proto::AgentRef::Holt,
            provider: Some(holt_proto::ProviderId("openai".into())),
            model: "openai/gpt-5.4".into(),
            reasoning: None,
            model_options: serde_json::Map::new(),
            cwd: data.path().to_string_lossy().into_owned(),
            permission_mode: Default::default(),
            auto_approve: false,
            attachments: Vec::new(),
            worktree: None,
            workflow_requested: false,
        }
    }

    #[tokio::test]
    async fn clear_and_duplicate_start_reply_over_the_real_rpc_transport() {
        use holt_rpc::methods;

        let (data, engine) = goal_engine();
        let chat = engine.service.runtime.chat("goal-chat");
        let _hold = chat.execution.lock().await;
        let client = holt_rpc::memory_client(Arc::new(engine.service.clone()));
        let params = serde_json::json!({
            "chatId": "goal-chat", "text": "old target",
            "messageId": "goal-message", "request": goal_request(&data),
        });
        let deadline = std::time::Duration::from_secs(2);
        let created =
            tokio::time::timeout(deadline, client.call(methods::CREATE_GOAL, params.clone()))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(created["status"], "active");
        let cleared = tokio::time::timeout(
            deadline,
            client.call(
                methods::CLEAR_GOAL,
                serde_json::json!({
                    "chatId": "goal-chat", "expectedGeneration": created["generation"],
                }),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(cleared, serde_json::json!({ "cleared": true }));
        let retried = tokio::time::timeout(deadline, client.call(methods::CREATE_GOAL, params))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(retried, serde_json::json!({ "goal": null }));
        let queue = chat.queue.lock().unwrap();
        assert!(queue.goal().is_none());
        assert!(queue.snapshot().pending.is_empty());
    }

    #[tokio::test]
    async fn old_verdict_cannot_write_to_a_paused_and_resumed_generation() {
        let (data, engine) = goal_engine();
        let service = &engine.service;
        let chat = service.runtime.chat("goal-chat");
        let _hold = chat.execution.lock().await;
        service
            .create_goal(serde_json::json!({
                "chatId": "goal-chat", "text": "old target", "request": goal_request(&data)
            }))
            .unwrap();
        let old_generation = chat
            .queue
            .lock()
            .unwrap()
            .goal()
            .unwrap()
            .generation
            .clone()
            .unwrap();
        service
            .set_goal_paused(serde_json::json!({
                "chatId": "goal-chat", "paused": true
            }))
            .unwrap();
        service
            .set_goal_paused(serde_json::json!({
                "chatId": "goal-chat", "paused": false
            }))
            .unwrap();
        let (new_goal, snapshot) = {
            let queue = chat.queue.lock().unwrap();
            (queue.goal().cloned().unwrap(), queue.snapshot())
        };
        assert_ne!(
            new_goal.generation.as_deref(),
            Some(old_generation.as_str())
        );
        assert_eq!(new_goal.status, GoalStatus::Active);
        assert_eq!(snapshot.pending.len(), 1);
        assert_eq!(snapshot.pending[0].goal_round, Some(GoalRoundKind::Resume));
        for verdict in ["COMPLETE", "CONTINUE", "BLOCKED"] {
            let report = parse_check_report(&format!(
                "{verdict}: late evidence\nNAME: stale name\nSTEPS:\n- [x] stale step"
            ))
            .unwrap();
            apply_verifier_report(service, &chat, &old_generation, Ok(report), false);
            let queue = chat.queue.lock().unwrap();
            assert_eq!(queue.goal(), Some(&new_goal), "{verdict}");
            assert_eq!(queue.snapshot(), snapshot, "{verdict}");
        }
        assert!(chat.transcript.read().unwrap().is_empty());
        let projected = service.runtime.chats.read().unwrap();
        assert_eq!(projected[0].goal.as_ref(), Some(&new_goal));
    }

    #[test]
    fn end_stats_format_compactly() {
        assert_eq!(compact_tokens(0), "0");
        assert_eq!(compact_tokens(999), "999");
        assert_eq!(compact_tokens(1_000), "1k");
        assert_eq!(compact_tokens(45_200), "45.2k");
        assert_eq!(compact_tokens(272_000), "272k");
        assert_eq!(compact_tokens(999_950), "1M");
        assert_eq!(format_duration(30), "under a minute");
        assert_eq!(format_duration(720), "12 min");
        assert_eq!(format_duration(3 * 3600), "3 h");
        assert_eq!(format_duration(3 * 3600 + 5 * 60), "3 h 5 min");
    }

    #[test]
    fn verdict_parse_is_strict_first_line() {
        assert_eq!(
            parse_verdict("COMPLETE: the tests pass"),
            Some(GoalVerdict::Complete("the tests pass".into()))
        );
        assert_eq!(
            parse_verdict("CONTINUE: login page still 500s"),
            Some(GoalVerdict::Continue("login page still 500s".into()))
        );
        assert_eq!(
            parse_verdict("BLOCKED: no database access"),
            Some(GoalVerdict::Blocked("no database access".into()))
        );
        // A reason-less CONTINUE/BLOCKED still parses.
        assert_eq!(
            parse_verdict("CONTINUE"),
            Some(GoalVerdict::Continue("no reason given".into()))
        );
        // A bare COMPLETE cites no evidence: no verdict at all, so the
        // caller counts an evaluation failure instead of clearing the goal.
        assert_eq!(parse_verdict("COMPLETE"), None);
        assert_eq!(parse_verdict("COMPLETE:"), None);
        assert_eq!(parse_verdict("COMPLETE:   "), None);
        // Anything else is no verdict — the caller counts a failure,
        // never a fabricated Continue.
        assert_eq!(parse_verdict("I think we should continue"), None);
        assert_eq!(parse_verdict(""), None);
        assert_eq!(parse_verdict("CONTINUED: nope"), None);
    }

    #[test]
    fn check_report_reads_the_card_blocks_after_the_verdict() {
        let report = parse_check_report(
            "CONTINUE: the tests are still missing\n\
             NAME: Ship the login page\n\
             STEPS:\n\
             - [x] build the form\n\
             - [ ] add the tests",
        )
        .expect("a verdict plus card blocks parses");
        assert_eq!(
            report.verdict,
            GoalVerdict::Continue("the tests are still missing".into())
        );
        assert_eq!(report.name.as_deref(), Some("Ship the login page"));
        assert_eq!(
            report.steps,
            vec![
                GoalStep {
                    text: "build the form".into(),
                    done: true,
                },
                GoalStep {
                    text: "add the tests".into(),
                    done: false,
                },
            ]
        );

        // The extras are optional: a bare verdict line leaves the card as
        // it was (the caller keeps the previous name and steps).
        let bare = parse_check_report("BLOCKED: no database access").unwrap();
        assert_eq!(bare.name, None);
        assert!(bare.steps.is_empty());

        // A garbled first line is no verdict at all, even with card blocks.
        assert!(parse_check_report("NAME: huh\n- [x] something").is_none());
    }

    #[test]
    fn check_report_caps_and_skips_sloppy_lines() {
        // Uppercase marks and `*` bullets count; empty step text and
        // non-task lines are skipped; the list caps out.
        let mut reply = String::from(
            "CONTINUE: keep going\nNAME: X\nSTEPS:\n- [X] done one\n* [ ] todo two\n- [ ] \n- not a task\n",
        );
        for ix in 0..10 {
            reply.push_str(&format!("- [ ] step {ix}\n"));
        }
        let report = parse_check_report(&reply).unwrap();
        assert_eq!(report.name.as_deref(), Some("X"));
        assert_eq!(report.steps.len(), MAX_GOAL_STEPS);
        assert!(report.steps[0].done);
        assert_eq!(report.steps[0].text, "done one");
        assert!(!report.steps[1].done);
        assert_eq!(report.steps[1].text, "todo two");

        // A long name trims to the cap; a long step text trims too.
        let long = parse_check_report(&format!(
            "CONTINUE: go\nNAME: {}\nSTEPS:\n- [ ] {}",
            "word ".repeat(30),
            "a".repeat(200)
        ))
        .unwrap();
        assert_eq!(long.name.unwrap().chars().count(), MAX_GOAL_NAME_CHARS);
        assert_eq!(long.steps[0].text.chars().count(), MAX_STEP_CHARS);
    }

    #[test]
    fn card_state_applies_only_when_fresh() {
        let mut goal = ChatGoalState {
            text: "ship it".into(),
            generation: None,
            name: None,
            steps: Vec::new(),
            status: GoalStatus::Active,
            iteration: 0,
            no_progress: 0,
            eval_failures: 0,
            started_at: Utc::now(),
            last_reason: None,
            objective_stated_at: None,
        };
        apply_card_state(
            &mut goal,
            Some("Ship it".into()),
            vec![GoalStep {
                text: "build".into(),
                done: false,
            }],
        );
        assert_eq!(goal.name.as_deref(), Some("Ship it"));
        assert_eq!(goal.steps.len(), 1);
        // A reply without the blocks keeps what the card already shows.
        apply_card_state(&mut goal, None, Vec::new());
        assert_eq!(goal.name.as_deref(), Some("Ship it"));
        assert_eq!(goal.steps.len(), 1);
    }

    #[test]
    fn card_state_prompt_echoes_the_shown_plan() {
        let mut goal = ChatGoalState {
            text: "ship it".into(),
            generation: None,
            name: None,
            steps: Vec::new(),
            status: GoalStatus::Active,
            iteration: 0,
            no_progress: 0,
            eval_failures: 0,
            started_at: Utc::now(),
            last_reason: None,
            objective_stated_at: None,
        };
        assert!(card_state_prompt(&goal).is_empty());
        goal.name = Some("Ship it".into());
        goal.steps = vec![
            GoalStep {
                text: "build".into(),
                done: true,
            },
            GoalStep {
                text: "test".into(),
                done: false,
            },
        ];
        let prompt = card_state_prompt(&goal);
        assert!(prompt.contains("NAME: Ship it"));
        assert!(prompt.contains("- [x] build"));
        assert!(prompt.contains("- [ ] test"));
    }

    #[test]
    fn truncate_respects_char_boundaries() {
        let text = "a".repeat(100);
        assert_eq!(truncate(&text, 800).len(), 100);
        // A multi-byte char is never split: two crabs (8 bytes) plus the
        // ellipsis, not 10 bytes of broken UTF-8.
        let emoji = "🦀".repeat(100);
        assert_eq!(truncate(&emoji, 10), "🦀🦀…");
    }
}
