//! Independent main-agent review, rework and reporting
//! (dynamic-orchestration §3.7, tasks 35–38): completed managed work enters
//! review, the main model checks the actual evidence package built by
//! [`review_input`] in a separate cancellable 120-second request that
//! never occupies the main execution lock or task slots, and the verdict,
//! report and rework input commit together under the task and evidence
//! versions they judged.

use std::sync::Arc;
use std::time::Duration;

use holt_core::agent::types::AgentMessage;
use holt_core::ai::types::AssistantContent;
use holt_proto::{ReviewVerdict, TaskPhase, TaskWaitReason};
use holt_rpc::orchestration::{
    OverallCheckItem, ReportEvidenceRef, ReportFileVersion, ReportVerdict, ReportVerification,
    TaskReportRecord, TimelineRecordKind,
};
use tokio_util::sync::CancellationToken;

use crate::agent::{AgentRun, AgentRuntime, ChatRuntime, TurnEnd, run_agent_command};
use crate::orchestration::model::TaskAction;
use crate::orchestration::review_input::{self, ParsedVerdict, ReviewInput};
use crate::orchestration::runtime::TaskRunParams;
use crate::orchestration::store::{NewTimelineRecord, TaskCollection};
use crate::orchestration::timeline;
use crate::usage::UsageKind;

/// The review's independent time budget (§3.7: 参考 Goal 的 120 秒超时).
pub(crate) const REVIEW_TIMEOUT: Duration = Duration::from_secs(120);

/// The link a review run's ephemeral runtime carries into its prompt and
/// tool assembly.
pub(crate) struct ReviewRunLink {
    pub(crate) task_id: String,
    pub(crate) review_input: String,
}

pub(crate) async fn system_prompt(
    review: &ReviewRunLink,
    cwd: &str,
    _catalog: &Catalog,
    _context_window: Option<u64>,
    _unadvertised: &[String],
) -> String {
    format!(
        "You are reviewing completed managed work for task `{}` in the main chat. Inspect the \
evidence below and the workspace (read-only tools only: ls, read, grep, read_chat, web_fetch). \
The executor's summary is a clue, not proof. Return ONE strict JSON object with fields: \
verdict (\"approve\", \"rework\", or \"needsUser\"), reason, unmet (array of strings), \
evidenceRefs (array of evidence ids from the material below), summary, limits (array). \
Approve only when the current evidence proves every acceptance criterion; cite only evidence \
ids present in the material. Working directory: {cwd}.\n\n{}",
        review.task_id, review.review_input
    )
}

use crate::skills::Catalog;

/// One in-flight review tracked with its owning root and a unique generation
/// id so root deletion never cancels sibling roots and a late unwind never
/// removes a newer review's token.
pub(crate) struct ActiveReview {
    pub(crate) root_chat_id: String,
    pub(crate) id: u64,
    pub(crate) cancel: CancellationToken,
}

/// Cancel an in-flight review for one task (stop/recheck path). The review
/// run observes its token and returns without submitting anything.
pub(crate) fn cancel_review(runtime: &AgentRuntime, task_id: &str) {
    if let Some(entry) = runtime
        .review_runs
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(task_id)
    {
        entry.cancel.cancel();
    }
}

/// Cancel every in-flight review belonging to one root chat (delete fence).
pub(crate) fn cancel_root_reviews(runtime: &AgentRuntime, root_chat_id: &str) {
    let tokens: Vec<_> = runtime
        .review_runs
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .values()
        .filter(|entry| entry.root_chat_id == root_chat_id)
        .map(|entry| entry.cancel.clone())
        .collect();
    for token in tokens {
        token.cancel();
    }
}

/// Cancel every in-flight review of the runtime (quit path).
pub(crate) fn cancel_all_reviews(runtime: &AgentRuntime) {
    let tokens: Vec<_> = runtime
        .review_runs
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .values()
        .map(|entry| entry.cancel.clone())
        .collect();
    for token in tokens {
        token.cancel();
    }
}

/// Run the independent review for a task that just landed at
/// `PendingCheck`. The driver awaits this after a managed completion; the
/// task executor stays busy for this task (one writer), the root/task
/// slots are released before calling, the main execution lock is never
/// touched.
pub(crate) async fn review_pending(
    runtime: Arc<AgentRuntime>,
    root_chat_id: String,
    task_id: String,
    params: TaskRunParams,
) {
    let Ok(collection) = runtime.task_collection(&root_chat_id) else {
        return;
    };
    let Some(task) = collection
        .snapshot()
        .tasks
        .into_iter()
        .find(|task| task.task_id == task_id)
    else {
        return;
    };
    if !task.managed || task.phase != TaskPhase::PendingCheck || task.unprocessed_inputs() > 0 {
        return;
    }
    let run_id = task.run_id.clone().unwrap_or_default();
    let root_cwd = {
        let chats = runtime
            .chats
            .read()
            .unwrap_or_else(|error| error.into_inner());
        chats
            .iter()
            .find(|chat| chat.id == root_chat_id)
            .and_then(|chat| chat.cwd.clone())
            .unwrap_or_default()
    };
    let input = match review_input::build(
        &runtime,
        &root_chat_id,
        &collection,
        &task,
        &run_id,
        std::path::Path::new(&root_cwd),
    ) {
        Ok(input) => input,
        Err(reason) => {
            if let Err(error) = collection.apply_task_action(&task_id, TaskAction::BeginReview) {
                tracing::debug!(target: "holt::orchestration", task_id = %task_id, %error, "review could not begin");
                return;
            }
            defer_review(
                &runtime,
                &collection,
                &root_chat_id,
                &task,
                &run_id,
                &params,
                &format!("review material could not be collected: {reason}"),
            );
            return;
        }
    };
    // Only work with actual evidence enters the automatic review: a
    // development task needs recorded command/test evidence, and an
    // investigation needs completed research tool results. A bare text
    // completion stays at the user's check (`PendingCheck`), exactly as an
    // unverifiable claim should — no model call is spent pretending a
    // claim is proof.
    let auto_due = match task.access {
        holt_proto::TaskAccess::Development => !input.commands.is_empty(),
        holt_proto::TaskAccess::Investigation => !input.research.is_empty(),
    };
    if !auto_due {
        return;
    }
    if let Err(error) = collection.apply_task_action(&task_id, TaskAction::BeginReview) {
        tracing::debug!(target: "holt::orchestration", task_id = %task_id, %error, "review could not begin");
        return;
    }
    let rendered = review_input::render_prompt(&input);
    let cancel = CancellationToken::new();
    let review_id = runtime
        .next_review_id
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    {
        let mut runs = runtime
            .review_runs
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(previous) = runs.insert(
            task_id.clone(),
            ActiveReview {
                root_chat_id: root_chat_id.clone(),
                id: review_id,
                cancel: cancel.clone(),
            },
        ) {
            previous.cancel.cancel();
        }
    }
    // Re-check after publishing our token: if stop/adjust/supplement landed
    // between `BeginReview` and `review_runs.insert`, unwind immediately
    // instead of running the model for up to 120 seconds.
    let still_reviewing = collection.snapshot().tasks.into_iter().any(|current| {
        current.task_id == task_id
            && current.phase == TaskPhase::Reviewing
            && current.revision == task.revision
            && current.run_id.as_deref() == Some(run_id.as_str())
    });
    if !still_reviewing || cancel.is_cancelled() {
        let mut runs = runtime
            .review_runs
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if runs
            .get(&task_id)
            .is_some_and(|entry| entry.id == review_id)
        {
            runs.remove(&task_id);
        }
        return;
    }
    let review_chat = Arc::new({
        let mut chat = ChatRuntime::new();
        chat.review = Some(Arc::new(ReviewRunLink {
            task_id: task_id.clone(),
            review_input: rendered,
        }));
        chat
    });
    *review_chat
        .cancel
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(cancel.clone());
    let permission_mode = {
        let chats = runtime
            .chats
            .read()
            .unwrap_or_else(|error| error.into_inner());
        chats
            .iter()
            .find(|chat| chat.id == root_chat_id)
            .and_then(|chat| chat.config.as_ref())
            .map(|config| config.permission_mode)
            .unwrap_or_default()
    };
    let prompt = format!(
        "Review task `{task_id}` at revision {} against its evidence.",
        task.revision
    );
    let run_future = run_agent_command(AgentRun {
        runtime: runtime.clone(),
        chat_id: root_chat_id.clone(),
        chat: review_chat.clone(),
        prompt,
        cwd: root_cwd.clone(),
        reasoning: params.reasoning,
        model: params.model.clone(),
        api_key: params.api_key.clone(),
        timestamp: chrono::Utc::now().timestamp_millis(),
        cancel: cancel.clone(),
        skills: params.skills.clone(),
        invocation: Vec::new(),
        permission_mode,
        plan_mode: false,
        provider_mode: false,
        search_backend: None,
        providers: None,
        attribution: None,
        stream_fn: runtime.stream_fn.clone(),
        resume: false,
        workflow_requested: false,
        dispatch: false,
        background: Vec::new(),
    });
    let timed = tokio::time::timeout(REVIEW_TIMEOUT, run_future).await;
    {
        let mut runs = runtime
            .review_runs
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if runs
            .get(&task_id)
            .is_some_and(|entry| entry.id == review_id)
        {
            runs.remove(&task_id);
        }
    }
    let usage = std::mem::take(
        &mut *review_chat
            .usage_pending
            .lock()
            .unwrap_or_else(|error| error.into_inner()),
    );
    crate::usage::book_auxiliary_usage(
        &runtime,
        &root_chat_id,
        UsageKind::Review,
        Some(&task_id),
        Some(&run_id),
        usage,
    );
    if cancel.is_cancelled() {
        return;
    }
    // The verdict cannot land if the task left Reviewing/stale target/run:
    // stop, revision change, or continue race drops the late result.
    let Some(current) = collection
        .snapshot()
        .tasks
        .into_iter()
        .find(|current| current.task_id == task_id)
    else {
        return;
    };
    if current.phase != TaskPhase::Reviewing
        || current.revision != task.revision
        || current.run_id.as_deref() != Some(run_id.as_str())
    {
        return;
    }
    let outcome = match timed {
        Err(_) => {
            cancel.cancel();
            Err(format!(
                "the review timed out after {} seconds",
                REVIEW_TIMEOUT.as_secs()
            ))
        }
        Ok(TurnEnd::Interrupted) => return,
        Ok(TurnEnd::Failed { reason }) => Err(format!("the review model failed: {reason}")),
        Ok(TurnEnd::Succeeded) => {
            let text = review_text(&review_chat);
            match review_input::parse_and_validate(&text, &input) {
                Ok(verdict) => Ok(verdict),
                Err(error) => Err(error),
            }
        }
    };
    let verdict = match outcome {
        Ok(verdict) => verdict,
        Err(reason) => {
            defer_review(
                &runtime,
                &collection,
                &root_chat_id,
                &current,
                &run_id,
                &params,
                &reason,
            );
            return;
        }
    };
    // Commit-time re-check: the evidence and file versions must still be
    // the exact ones the verdict judged; a change makes the verdict stale.
    if !input.still_current() {
        defer_review(
            &runtime,
            &collection,
            &root_chat_id,
            &current,
            &run_id,
            &params,
            "related files changed while the review was in flight; the old verdict was discarded",
        );
        return;
    }
    let fresh = match review_input::build(
        &runtime,
        &root_chat_id,
        &collection,
        &current,
        &run_id,
        std::path::Path::new(&root_cwd),
    ) {
        Ok(fresh) => fresh,
        Err(reason) => {
            defer_review(
                &runtime,
                &collection,
                &root_chat_id,
                &current,
                &run_id,
                &params,
                &format!("review evidence could not be re-checked: {reason}"),
            );
            return;
        }
    };
    if fresh.evidence_digest != input.evidence_digest {
        defer_review(
            &runtime,
            &collection,
            &root_chat_id,
            &current,
            &run_id,
            &params,
            "the review evidence changed while the review was in flight; the old verdict was \
             discarded",
        );
        return;
    }
    submit_verdict(
        &runtime,
        &collection,
        &root_chat_id,
        &current,
        &run_id,
        &input,
        verdict,
        &params,
    )
    .await;
}

fn review_text(chat: &ChatRuntime) -> String {
    let history = chat
        .history
        .read()
        .unwrap_or_else(|error| error.into_inner());
    history
        .iter()
        .rev()
        .find_map(|message| match message {
            AgentMessage::Assistant(assistant) => {
                let text = assistant
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        AssistantContent::Text(text) => Some(text.text.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                (!text.trim().is_empty()).then_some(text)
            }
            _ => None,
        })
        .unwrap_or_default()
}

/// The evidence refs a verdict cited: each cited id is mapped to the
/// run/evidence pointer role the report carries. Research refs ride under
/// the current run with their stable research id.
fn cited_refs(input: &ReviewInput, refs: &[String]) -> Vec<ReportEvidenceRef> {
    refs.iter()
        .map(|reference| {
            let (run_id, evidence_id) = reference
                .split_once(':')
                .filter(|(run, _)| !run.is_empty() && !run.starts_with("research"))
                .map(|(run, id)| (run.to_string(), id.to_string()))
                .unwrap_or_else(|| (input.run_id.clone(), reference.clone()));
            ReportEvidenceRef {
                task_id: Some(input.task_id.clone()),
                run_id,
                evidence_id,
            }
        })
        .collect()
}

fn report_file_versions(input: &ReviewInput) -> Vec<ReportFileVersion> {
    input
        .file_versions()
        .iter()
        .map(|(path, version)| match version {
            crate::orchestration::writes::ContentVersion::Absent => ReportFileVersion {
                path: path.display().to_string(),
                hash: None,
                len: 0,
                absent: true,
            },
            crate::orchestration::writes::ContentVersion::Present { hash, len } => {
                ReportFileVersion {
                    path: path.display().to_string(),
                    hash: Some(hash.clone()),
                    len: *len,
                    absent: false,
                }
            }
            crate::orchestration::writes::ContentVersion::Unseen => ReportFileVersion {
                path: path.display().to_string(),
                hash: None,
                len: 0,
                absent: false,
            },
        })
        .collect()
}

fn verification_lines(input: &ReviewInput) -> Vec<ReportVerification> {
    let mut lines = Vec::new();
    for change in &input.changes {
        lines.push(ReportVerification {
            label: format!("Changed file {}", change.path.display()),
            detail: if change.stale {
                "changed after the recorded evidence (stale)".into()
            } else {
                change
                    .diff_excerpt
                    .clone()
                    .unwrap_or_else(|| "diff recorded".into())
            },
            passed: !change.stale,
            task_id: Some(input.task_id.clone()),
            command: None,
        });
    }
    for command in &input.commands {
        let detail = format!(
            "`{}` exited {} ({}){}",
            command.command,
            command
                .exit_code
                .map(|code| code.to_string())
                .unwrap_or_else(|| "unknown".into()),
            command.verdict,
            if command.stale_files.is_empty() {
                String::new()
            } else {
                format!(", stale for {}", command.stale_files.len())
            }
        );
        lines.push(ReportVerification {
            label: "Test command".into(),
            detail,
            passed: command.passed,
            task_id: Some(input.task_id.clone()),
            command: Some(command.command.clone()),
        });
    }
    for research in &input.research {
        lines.push(ReportVerification {
            label: format!("Research {}", research.tool),
            detail: research.output_excerpt.chars().take(400).collect(),
            passed: true,
            task_id: Some(input.task_id.clone()),
            command: None,
        });
    }
    lines
}

fn task_usage(
    runtime: &AgentRuntime,
    root_chat_id: &str,
    task_id: &str,
) -> holt_rpc::orchestration::TaskUsageSummary {
    crate::usage::task_usage_totals(&runtime.data_dir, root_chat_id)
        .get(task_id)
        .map(|totals| holt_rpc::orchestration::TaskUsageSummary {
            gross_tokens: totals.gross,
            records: totals.records,
        })
        .unwrap_or_default()
}

fn timeline_new_for_report(
    report: &TaskReportRecord,
    record_id: &str,
    at: i64,
) -> NewTimelineRecord {
    NewTimelineRecord {
        id: record_id.to_string(),
        kind: TimelineRecordKind::TaskReport,
        request_id: Some(format!("review-{}", report.report_id)),
        task_id: Some(report.task_id.clone()),
        report_id: Some(report.report_id.clone()),
        prompt: None,
        supersedes: None,
        retry_of: None,
        at,
        visible: true,
        request: None,
    }
}

/// A review that could not produce a valid, current verdict returns the
/// task visibly to `PendingCheck` (never Passed), records the reason as a
/// report/timeline note, and leaves the review field clear so the user can
/// accept/retry or send a supplement.
fn defer_review(
    runtime: &AgentRuntime,
    collection: &Arc<TaskCollection>,
    root_chat_id: &str,
    task: &holt_proto::ChatTask,
    run_id: &str,
    _params: &TaskRunParams,
    reason: &str,
) {
    let report_id = timeline::report_record_id(&task.task_id, task.revision, task.attempt);
    let at = chrono::Utc::now().timestamp_millis();
    let report = TaskReportRecord {
        report_id: report_id.clone(),
        root_chat_id: root_chat_id.to_string(),
        task_id: task.task_id.clone(),
        task_title: task.title.clone(),
        revision: task.revision,
        run_id: run_id.to_string(),
        verdict: ReportVerdict::NeedsUser,
        effect: format!("Review did not settle the work: {reason}"),
        verification: Vec::new(),
        unmet: vec![reason.to_string()],
        limits: vec!["Waiting for a valid review verdict.".into()],
        evidence_refs: Vec::new(),
        usage: task_usage(runtime, root_chat_id, &task.task_id),
        file_versions: Vec::new(),
        overall_items: Vec::new(),
        at,
    };
    let timeline_id = format!("{report_id}-timeline");
    let new_timeline = timeline_new_for_report(&report, &timeline_id, at);
    if let Err(error) = collection.apply_task_action_with_report_and_rework(
        &task.task_id,
        TaskAction::ReviewDeferred,
        &report,
        new_timeline,
        Some(run_id),
        None,
    ) {
        tracing::warn!(
            target: "holt::orchestration",
            task_id = %task.task_id,
            %error,
            "a deferred review could not be recorded"
        );
    }
}

#[allow(clippy::too_many_arguments)]
async fn submit_verdict(
    runtime: &Arc<AgentRuntime>,
    collection: &Arc<TaskCollection>,
    root_chat_id: &str,
    task: &holt_proto::ChatTask,
    run_id: &str,
    input: &ReviewInput,
    verdict: ParsedVerdict,
    params: &TaskRunParams,
) {
    let at = chrono::Utc::now().timestamp_millis();
    let (action, report_verdict, effect, unmet, limits, refs, action_verdict) = match verdict {
        ParsedVerdict::Approve {
            reason,
            summary,
            limits,
            evidence_refs,
        } => {
            let effect = if !summary.is_empty() {
                summary.clone()
            } else if !reason.is_empty() {
                reason
            } else {
                "The review verified the work against its evidence.".into()
            };
            (
                TaskAction::SubmitReview {
                    revision: task.revision,
                    verdict: ReviewVerdict::Approve,
                },
                ReportVerdict::Approved,
                effect,
                Vec::new(),
                limits,
                cited_refs(input, &evidence_refs),
                None,
            )
        }
        ParsedVerdict::Rework {
            reason,
            unmet,
            summary,
            limits,
            evidence_refs,
        } => {
            let effect = if !summary.is_empty() {
                summary.clone()
            } else if !reason.is_empty() {
                reason.clone()
            } else {
                unmet.join("; ")
            };
            if task.attempt >= crate::orchestration::model::MAX_AUTO_REWORKS {
                // Past the automatic rework cap: park visibly on the user
                // without queuing a phantom `rework-...-a3` defect note.
                (
                    TaskAction::SubmitReview {
                        revision: task.revision,
                        verdict: ReviewVerdict::NeedsUser {
                            reason: if reason.is_empty() {
                                "automatic rework cap reached".into()
                            } else {
                                reason
                            },
                        },
                    },
                    ReportVerdict::NeedsUser,
                    effect,
                    unmet,
                    limits,
                    cited_refs(input, &evidence_refs),
                    None,
                )
            } else {
                let attempt = task.attempt + 1;
                let input_id = format!("rework-{}-r{}-a{attempt}", task.task_id, task.revision);
                let payload = rework_payload(&unmet, &reason, &summary);
                (
                    TaskAction::SubmitReview {
                        revision: task.revision,
                        verdict: ReviewVerdict::Rework {
                            input_id: input_id.clone(),
                        },
                    },
                    ReportVerdict::Rework,
                    effect,
                    unmet,
                    limits,
                    cited_refs(input, &evidence_refs),
                    Some((input_id, payload)),
                )
            }
        }
        ParsedVerdict::NeedsUser {
            reason,
            unmet,
            summary,
            limits,
            evidence_refs,
        } => {
            let effect = if !summary.is_empty() {
                summary.clone()
            } else if !reason.is_empty() {
                reason.clone()
            } else {
                unmet.join("; ")
            };
            (
                TaskAction::SubmitReview {
                    revision: task.revision,
                    verdict: ReviewVerdict::NeedsUser {
                        reason: reason.clone(),
                    },
                },
                ReportVerdict::NeedsUser,
                effect,
                unmet,
                limits,
                cited_refs(input, &evidence_refs),
                None,
            )
        }
    };
    let report_id = timeline::report_record_id(&task.task_id, task.revision, task.attempt);
    let report = TaskReportRecord {
        report_id: report_id.clone(),
        root_chat_id: root_chat_id.to_string(),
        task_id: task.task_id.clone(),
        task_title: task.title.clone(),
        revision: task.revision,
        run_id: run_id.to_string(),
        verdict: report_verdict,
        effect,
        verification: verification_lines(input),
        unmet,
        limits,
        evidence_refs: refs,
        usage: task_usage(runtime, root_chat_id, &task.task_id),
        file_versions: report_file_versions(input),
        overall_items: Vec::new(),
        at,
    };
    let timeline_id = format!("{report_id}-timeline");
    let new_timeline = timeline_new_for_report(&report, &timeline_id, at);
    // Commit the optional rework defect note (payload, receipt, inbox entry),
    // the review transition, the report body, and the timeline record together
    // under one frame lock so a stale/stopped/failed verdict never leaves a
    // stray rework note in the task inbox.
    let rework_request_id = action_verdict.as_ref().map(|_| {
        format!(
            "review-rework-{}-r{}-a{}",
            task.task_id,
            task.revision,
            task.attempt + 1
        )
    });
    let rework = match (&action_verdict, &rework_request_id) {
        (Some((input_id, payload)), Some(request_id)) => {
            Some(crate::orchestration::store::PendingRework {
                request_id,
                input_id,
                payload,
            })
        }
        _ => None,
    };
    let committed = collection.apply_task_action_with_report_and_rework(
        &task.task_id,
        action,
        &report,
        new_timeline,
        Some(run_id),
        rework,
    );
    let (updated, _timeline, _) = match committed {
        Ok(committed) => committed,
        Err(error) => {
            tracing::warn!(
                target: "holt::orchestration",
                task_id = %task.task_id,
                %error,
                "a review verdict could not commit (stale target, stop, or duplicate)"
            );
            return;
        }
    };
    match updated.phase {
        TaskPhase::Passed => {
            crate::orchestration::dependencies::prerequisite_passed(
                runtime,
                root_chat_id,
                &task.task_id,
            );
        }
        TaskPhase::Reworking => {
            if let Ok(table) = runtime.task_driver(root_chat_id)
                && let Err(error) = table.enqueue_inbox_turn(&task.task_id, params.clone())
            {
                tracing::warn!(
                    target: "holt::orchestration",
                    task_id = %task.task_id,
                    %error,
                    "a review rework turn could not be queued"
                );
            }
        }
        TaskPhase::Waiting => {
            // Cap reached or user decision required: no automatic run.
            let _ = TaskWaitReason::User;
        }
        _ => {}
    }
}

fn rework_payload(unmet: &[String], reason: &str, summary: &str) -> String {
    let mut text = String::from(
        "The independent review found defects that must be fixed in this same task. Fix them, \
re-run the relevant tests, and report what changed.\n",
    );
    if !unmet.is_empty() {
        text.push_str("\nUnmet items:\n");
        for item in unmet {
            text.push_str(&format!("- {item}\n"));
        }
    }
    if !reason.trim().is_empty() {
        text.push_str(&format!("\nReviewer reason: {}\n", reason.trim()));
    }
    if !summary.trim().is_empty() {
        text.push_str(&format!("\nReview summary: {}\n", summary.trim()));
    }
    text
}

// ---------------------------------------------------------------------------
// Overall check (task 38)
// ---------------------------------------------------------------------------

fn report_file_version_stale(version: &ReportFileVersion) -> bool {
    let disk = crate::orchestration::writes::disk_version(std::path::Path::new(&version.path));
    match (version.absent, disk) {
        (true, crate::orchestration::writes::ContentVersion::Absent) => false,
        (false, crate::orchestration::writes::ContentVersion::Present { hash, len }) => {
            version.hash.as_deref() != Some(hash.as_str()) || version.len != len
        }
        _ => true,
    }
}

fn latest_report_is_current(
    task: &holt_proto::ChatTask,
    report: &TaskReportRecord,
) -> Result<(), String> {
    if report.verdict != ReportVerdict::Approved {
        return Err(format!(
            "the last report verdict is {:?}, not approved",
            report.verdict
        ));
    }
    if report.revision != task.revision {
        return Err(format!(
            "the last report judged revision {}, but the task moved to revision {}",
            report.revision, task.revision
        ));
    }
    if task
        .run_id
        .as_deref()
        .is_some_and(|run| report.run_id != run)
    {
        return Err(format!(
            "the last report judged run {}, but the task is on run {}",
            report.run_id,
            task.run_id.as_deref().unwrap_or("none")
        ));
    }
    for version in &report.file_versions {
        if report_file_version_stale(version) {
            return Err(format!(
                "related file changed after the report: {}",
                version.path
            ));
        }
    }
    Ok(())
}

/// The frozen task set an overall check judges: one item per managed task,
/// with the revision/run and phase at request time. Independent
/// discussions are excluded; work added afterwards is not included.
pub(crate) fn freeze_overall_items(
    runtime: &AgentRuntime,
    collection: &TaskCollection,
    root_chat_id: &str,
    cwd: &std::path::Path,
) -> Vec<OverallCheckItem> {
    collection
        .snapshot()
        .tasks
        .into_iter()
        .filter(|task| task.managed)
        .map(|task| {
            let latest_report = collection
                .reports_for_task(&task.task_id)
                .into_iter()
                .next();
            let run_id = task.run_id.clone();
            let mut stale = false;
            let (verdict, detail, verified) = match task.phase {
                TaskPhase::Passed => {
                    let current = latest_report
                        .as_ref()
                        .ok_or_else(|| "passed without a stored report".to_string())
                        .and_then(|report| latest_report_is_current(&task, report));
                    match current {
                        Ok(()) => (
                            ReportVerdict::Approved,
                            format!("verified at revision {}", task.revision),
                            true,
                        ),
                        Err(reason) => {
                            stale = true;
                            (ReportVerdict::NeedsUser, reason, false)
                        }
                    }
                }
                TaskPhase::PendingCheck | TaskPhase::Reviewing => {
                    let run = task.run_id.clone().unwrap_or_default();
                    match review_input::build(runtime, root_chat_id, collection, &task, &run, cwd) {
                        Ok(input) => match input.approval_blocker() {
                            Some(blocker) => {
                                let missing_environment = blocker.contains("test")
                                    || blocker.contains("environment")
                                    || blocker.contains("no test");
                                (
                                    ReportVerdict::NeedsUser,
                                    if missing_environment {
                                        format!("missing verification evidence: {blocker}")
                                    } else {
                                        blocker
                                    },
                                    false,
                                )
                            }
                            None if task.phase == TaskPhase::Reviewing => {
                                (ReportVerdict::Running, "review is in flight".into(), false)
                            }
                            None => (ReportVerdict::Pending, "waiting for review".into(), false),
                        },
                        Err(reason) => (
                            ReportVerdict::NeedsUser,
                            format!("evidence could not be collected: {reason}"),
                            false,
                        ),
                    }
                }
                TaskPhase::Reworking => (
                    ReportVerdict::Pending,
                    "rework is queued for the same task".into(),
                    false,
                ),
                TaskPhase::Waiting => {
                    let detail = if task.unprocessed_inputs() > 0 {
                        "has unprocessed supplements".into()
                    } else if let Some(reason) = &task.waiting_for {
                        format!("waiting: {reason:?}")
                    } else {
                        "still queued".into()
                    };
                    (ReportVerdict::Pending, detail, false)
                }
                TaskPhase::Running | TaskPhase::Stopping => {
                    (ReportVerdict::Running, "still running".into(), false)
                }
                TaskPhase::Failed => (
                    ReportVerdict::NeedsUser,
                    "the last run failed".into(),
                    false,
                ),
                TaskPhase::Stopped => (
                    ReportVerdict::NeedsUser,
                    "stopped before passing".into(),
                    false,
                ),
                TaskPhase::Interrupted => (
                    ReportVerdict::NeedsUser,
                    "interrupted without terminal evidence".into(),
                    false,
                ),
                TaskPhase::Idle => (ReportVerdict::Pending, "not started".into(), false),
            };
            OverallCheckItem {
                task_id: task.task_id,
                title: task.title,
                revision: task.revision,
                run_id,
                phase: task.phase,
                verdict,
                detail,
                stale,
                verified: verified && !stale,
            }
        })
        .collect()
}

/// Run one overall check (task 38): freeze the request-time managed task
/// set/versions/evidence, classify every item distinctly, and publish one
/// report + timeline projection. Shared by `CommandChatTask::overallCheck`
/// and the main agent's dispatch tool. No model call is required; new work
/// or later edits never enter this frozen report.
pub(crate) fn run_overall_check(
    runtime: &AgentRuntime,
    collection: &TaskCollection,
    root_chat_id: &str,
    request_id: &str,
) -> Result<TaskReportRecord, String> {
    let safe = if crate::store::id_is_path_safe(request_id) {
        request_id.to_string()
    } else {
        let digest = crate::orchestration::writes::hash(request_id.as_bytes());
        digest.chars().take(16).collect()
    };
    let report_id = format!("overall-{safe}");
    let timeline_id = format!("overall-{safe}-timeline");
    if collection
        .timeline_record(&timeline_id)
        .ok()
        .flatten()
        .is_some()
    {
        // Replay under the same requestId returns the already-published
        // report without adding a second row.
        let bytes = std::fs::read(
            collection_dir_for(runtime, root_chat_id)
                .join("reports")
                .join(format!("{report_id}.json")),
        )
        .map_err(|error| error.to_string())?;
        return serde_json::from_slice::<TaskReportRecord>(&bytes)
            .map_err(|error| error.to_string());
    }
    let cwd = {
        let chats = runtime
            .chats
            .read()
            .unwrap_or_else(|error| error.into_inner());
        chats
            .iter()
            .find(|chat| chat.id == root_chat_id)
            .and_then(|chat| chat.cwd.clone())
            .unwrap_or_else(|| ".".to_string())
    };
    let items = freeze_overall_items(
        runtime,
        collection,
        root_chat_id,
        std::path::Path::new(&cwd),
    );
    let verified_count = items
        .iter()
        .filter(|item| item.verified && !item.stale)
        .count();
    let running_count = items
        .iter()
        .filter(|item| {
            matches!(
                item.verdict,
                ReportVerdict::Running | ReportVerdict::Pending
            )
        })
        .count();
    let stale_count = items.iter().filter(|item| item.stale).count();
    let missing_count = items
        .iter()
        .filter(|item| !item.verified && !item.stale && item.verdict == ReportVerdict::NeedsUser)
        .count();
    let all_verified = !items.is_empty() && verified_count == items.len();
    let verdict = if all_verified {
        ReportVerdict::Approved
    } else if !items.is_empty() && running_count == items.len() {
        ReportVerdict::Running
    } else {
        ReportVerdict::NeedsUser
    };
    let effect = if items.is_empty() {
        "No managed tasks exist to check as a whole.".to_string()
    } else if all_verified {
        format!(
            "All {verified_count} managed task(s) are individually verified against their current \
             evidence; no item is running, stale, or missing verification."
        )
    } else {
        format!(
            "Overall check frozen at request time: {verified_count} verified, {running_count} \
             unfinished/in review, {stale_count} stale, {missing_count} missing evidence or \
             blocked. A single passing item does not verify the combination."
        )
    };
    let unmet: Vec<String> = items
        .iter()
        .filter(|item| !item.verified)
        .map(|item| format!("{} ({}): {}", item.title, item.task_id, item.detail))
        .collect();
    let verification: Vec<ReportVerification> = items
        .iter()
        .map(|item| ReportVerification {
            label: format!("Task {}", item.title),
            detail: format!(
                "{} — {}",
                item.detail,
                if item.stale {
                    "stale"
                } else if item.verified {
                    "verified"
                } else {
                    "not verified"
                }
            ),
            passed: item.verified && !item.stale,
            task_id: Some(item.task_id.clone()),
            command: None,
        })
        .collect();
    let evidence_refs: Vec<ReportEvidenceRef> = items
        .iter()
        .filter_map(|item| {
            collection
                .reports_for_task(&item.task_id)
                .into_iter()
                .next()
                .map(|report| ReportEvidenceRef {
                    task_id: Some(item.task_id.clone()),
                    run_id: report.run_id,
                    evidence_id: report.report_id,
                })
        })
        .collect();
    let managed_ids: std::collections::HashSet<&str> =
        items.iter().map(|item| item.task_id.as_str()).collect();
    let usage = crate::usage::task_usage_totals(&runtime.data_dir, root_chat_id)
        .into_iter()
        .filter(|(task_id, _)| managed_ids.contains(task_id.as_str()))
        .fold(
            holt_rpc::orchestration::TaskUsageSummary::default(),
            |sum, (_, totals)| holt_rpc::orchestration::TaskUsageSummary {
                gross_tokens: sum.gross_tokens + totals.gross,
                records: sum.records + totals.records,
            },
        );
    let at = chrono::Utc::now().timestamp_millis();
    let report = TaskReportRecord {
        report_id: report_id.clone(),
        root_chat_id: root_chat_id.to_string(),
        task_id: String::new(),
        task_title: String::new(),
        revision: 0,
        run_id: String::new(),
        verdict,
        effect: effect.clone(),
        verification,
        unmet: unmet.clone(),
        limits: vec![
            "Frozen at request time: tasks, revisions, and evidence references added or changed \
             afterwards are not included."
                .into(),
            "Missing test evidence is returned to the executor and follows the normal approval \
             flow."
                .into(),
        ],
        evidence_refs,
        usage,
        file_versions: Vec::new(),
        overall_items: items.clone(),
        at,
    };
    let new_timeline = NewTimelineRecord {
        id: timeline_id,
        kind: TimelineRecordKind::OverallCheck,
        request_id: Some(request_id.to_string()),
        task_id: None,
        report_id: Some(report_id.clone()),
        prompt: None,
        supersedes: None,
        retry_of: None,
        at,
        visible: true,
        request: None,
    };
    collection
        .publish_report(&report, new_timeline)
        .map_err(|error| error.to_string())?;
    Ok(report)
}

fn collection_dir_for(runtime: &AgentRuntime, root_chat_id: &str) -> std::path::PathBuf {
    crate::orchestration::store::collection_dir(&runtime.data_dir, root_chat_id)
        .unwrap_or_else(|| runtime.data_dir.join("orchestration").join(root_chat_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_task(phase: TaskPhase, revision: u32, run_id: Option<&str>) -> holt_proto::ChatTask {
        let mut task = holt_proto::ChatTask::new(
            "chat-1".into(),
            "task-1".into(),
            holt_proto::TaskSeed {
                title: "Task".into(),
                source: holt_proto::TaskSource::Root,
                source_revision: 0,
                created_by: holt_proto::TaskCreator::MainAgent,
                access: holt_proto::TaskAccess::Development,
                managed: true,
                objective: "obj".into(),
                criteria: vec!["ok".into()],
                depends_on: Vec::new(),
            },
        );
        task.phase = phase;
        task.revision = revision;
        task.run_id = run_id.map(str::to_string);
        task
    }

    fn sample_report(verdict: ReportVerdict, revision: u32, run_id: &str) -> TaskReportRecord {
        TaskReportRecord {
            report_id: "report-1".into(),
            root_chat_id: "chat-1".into(),
            task_id: "task-1".into(),
            task_title: "Task".into(),
            revision,
            run_id: run_id.into(),
            verdict,
            effect: "done".into(),
            verification: Vec::new(),
            unmet: Vec::new(),
            limits: Vec::new(),
            evidence_refs: Vec::new(),
            usage: Default::default(),
            file_versions: Vec::new(),
            overall_items: Vec::new(),
            at: 1,
        }
    }

    #[test]
    fn latest_report_is_current_requires_approved_verdict_and_matching_run() {
        let task = sample_task(TaskPhase::Passed, 2, Some("run-2"));
        assert!(
            latest_report_is_current(&task, &sample_report(ReportVerdict::NeedsUser, 2, "run-2"))
                .is_err()
        );
        assert!(
            latest_report_is_current(&task, &sample_report(ReportVerdict::Approved, 2, "run-1"))
                .is_err()
        );
        assert!(
            latest_report_is_current(&task, &sample_report(ReportVerdict::Approved, 2, "run-2"))
                .is_ok()
        );
    }

    #[test]
    fn cancel_root_reviews_leaves_other_roots_running() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = AgentRuntime::new(
            "dev-1".into(),
            holt_proto::WorkspaceScope::Local,
            dir.path().to_path_buf(),
            Vec::new(),
            None,
            crate::mcp::McpPool::load(dir.path()).unwrap(),
            None,
        );
        let root_a = CancellationToken::new();
        let root_b = CancellationToken::new();
        {
            let mut runs = runtime.review_runs.lock().unwrap();
            runs.insert(
                "task-a".into(),
                ActiveReview {
                    root_chat_id: "root-a".into(),
                    id: 1,
                    cancel: root_a.clone(),
                },
            );
            runs.insert(
                "task-b".into(),
                ActiveReview {
                    root_chat_id: "root-b".into(),
                    id: 2,
                    cancel: root_b.clone(),
                },
            );
        }
        cancel_root_reviews(&runtime, "root-a");
        assert!(root_a.is_cancelled());
        assert!(!root_b.is_cancelled());
    }
}
