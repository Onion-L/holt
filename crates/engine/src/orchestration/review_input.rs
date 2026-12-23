//! Review input material (dynamic-orchestration §3.6/§3.7, task 34):
//! gathers everything the main agent's independent review may rely on —
//! the task's current objective and criteria, the actual changed files with
//! their evidence versions, the commands and exit statuses that ran, the
//! research basis of an investigation, and every missing or stale piece —
//! bound to `(taskId, revision, runId, evidenceDigest)`.
//!
//! The collector is read-only and root-scoped: only this task's own
//! evidence document and its own conversation contribute. Executor prose
//! rides along as a clue only and never satisfies a criterion by itself.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::Serialize;
use sha2::{Digest, Sha256};

use holt_core::agent::types::AgentMessage;
use holt_core::ai::types::AssistantContent;
use holt_proto::{ChatTask, TaskAccess};
use holt_rpc::orchestration::ReportVerdict;

use crate::agent::AgentRuntime;
use crate::orchestration::evidence::{EvidenceGap, EvidenceStore, OpEvidence, Verdict};
use crate::orchestration::store::TaskCollection;
use crate::orchestration::writes::{ContentVersion, disk_version};

/// The largest excerpt kept from one diff/output in the review prompt.
const EXCERPT_LIMIT: usize = 1600;
/// How many characters of the whole review input may be handed to the model;
/// genuinely omitted material is marked truncated rather than silently cut.
const MATERIAL_LIMIT: usize = 48 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReviewChange {
    pub path: PathBuf,
    pub op_id: String,
    pub run_id: String,
    pub current_run: bool,
    pub before: ContentVersion,
    pub after: ContentVersion,
    pub current_disk: ContentVersion,
    pub stale: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff_excerpt: Option<String>,
    pub diff_truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReviewCommand {
    pub op_id: String,
    pub run_id: String,
    pub current_run: bool,
    pub command: String,
    pub exit_code: Option<i64>,
    pub verdict: String,
    pub passed: bool,
    pub failed: bool,
    /// A later run of the same command superseded this result (kept for the
    /// prior-failure / this-round-fix relationship, not a current blocker).
    #[serde(default)]
    pub resolved: bool,
    pub stale_files: Vec<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_excerpt: Option<String>,
    pub output_truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReviewResearch {
    pub reference: String,
    pub tool: String,
    pub input_summary: String,
    pub output_excerpt: String,
    pub output_truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PriorReview {
    pub report_id: String,
    pub attempt: u32,
    pub revision: u32,
    pub verdict: ReportVerdict,
    pub effect: String,
    pub unmet: Vec<String>,
    pub resolved_now: bool,
}

/// The whole bounded review package. Serialized into the review prompt and
/// hashed for the verdict's `evidenceDigest` binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReviewInput {
    pub task_id: String,
    pub title: String,
    pub objective: String,
    pub criteria: Vec<String>,
    pub access: TaskAccess,
    pub managed: bool,
    pub revision: u32,
    pub run_id: String,
    pub evidence_digest: String,
    pub changes: Vec<ReviewChange>,
    pub commands: Vec<ReviewCommand>,
    pub research: Vec<ReviewResearch>,
    pub gaps: Vec<String>,
    pub failed_tests: Vec<String>,
    pub stale_files: Vec<PathBuf>,
    pub prior_reviews: Vec<PriorReview>,
    pub supplements: Vec<String>,
    pub executor_summary_clue: String,
    pub truncated: bool,
    /// File versions the digest was computed against (not serialized to
    /// the model; used by commit-time stale checks).
    #[serde(skip)]
    file_versions: Vec<(PathBuf, ContentVersion)>,
    #[serde(skip)]
    valid_refs: BTreeSet<String>,
}

impl ReviewInput {
    /// Every evidence reference id the model may cite. Anything else is a
    /// fabricated reference and cannot support a verdict.
    pub(crate) fn valid_evidence_refs(&self) -> &BTreeSet<String> {
        &self.valid_refs
    }

    pub(crate) fn file_versions(&self) -> &[(PathBuf, ContentVersion)] {
        &self.file_versions
    }

    /// Whether the collected evidence is complete enough to support an
    /// `approve` verdict. `Err` names the concrete gap the engine must
    /// refuse to pass.
    pub(crate) fn approval_blocker(&self) -> Option<String> {
        if self.truncated {
            return Some("the review material was truncated before the model saw all of it".into());
        }
        if !self.failed_tests.is_empty() {
            return Some(format!(
                "test failure still stands: {}",
                self.failed_tests.join("; ")
            ));
        }
        if !self.stale_files.is_empty() {
            return Some(format!(
                "related files changed after the evidence was recorded: {}",
                self.stale_files
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if self
            .commands
            .iter()
            .any(|command| !command.resolved && !command.passed && !command.failed)
        {
            return Some("a test command's result is unverified or stale".into());
        }
        if !self.gaps.is_empty() {
            return Some(self.gaps.join("; "));
        }
        if self.access == TaskAccess::Investigation && self.research.is_empty() {
            return Some("the investigation holds no verifiable research basis".into());
        }
        if self.access == TaskAccess::Development && self.changes.is_empty() {
            return Some("no changed file evidence exists for the development work".into());
        }
        None
    }

    /// Re-verify the file versions recorded at review-input build time; a
    /// changed file means the verdict is now stale.
    pub(crate) fn still_current(&self) -> bool {
        self.file_versions
            .iter()
            .all(|(path, version)| disk_version(path) == *version)
    }
}

fn excerpt(text: &str, limit: usize) -> (String, bool) {
    if text.chars().count() <= limit {
        return (text.to_string(), false);
    }
    (text.chars().take(limit).collect::<String>() + "…", true)
}

fn output_excerpt(store: &EvidenceStore, output_id: Option<&str>) -> (Option<String>, bool) {
    let Some(id) = output_id else {
        return (None, false);
    };
    match store.get(id) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            let (text, truncated) = excerpt(&text, EXCERPT_LIMIT);
            (Some(text), truncated)
        }
        Err(error) => (Some(format!("(output unavailable: {error})")), false),
    }
}

/// Extract completed research tool calls and their results from the task's
/// own History — the verifiable basis of an investigation task. Only
/// completed call→result pairs count; the executor's final prose is just a
/// clue.
fn collect_research(history: &[AgentMessage]) -> (Vec<ReviewResearch>, String) {
    #[derive(Clone)]
    struct PendingCall {
        name: String,
        input: String,
    }
    let mut calls: Vec<(String, PendingCall)> = Vec::new();
    let mut results: Vec<(String, String)> = Vec::new();
    let mut summary = String::new();
    for message in history {
        match message {
            AgentMessage::Assistant(assistant) => {
                let mut text = Vec::new();
                for block in &assistant.content {
                    match block {
                        AssistantContent::ToolCall(call) => {
                            let input = serde_json::to_string(&call.arguments).unwrap_or_default();
                            calls.push((
                                call.id.clone(),
                                PendingCall {
                                    name: call.name.clone(),
                                    input: input.chars().take(240).collect(),
                                },
                            ));
                        }
                        AssistantContent::Text(part) => text.push(part.text.clone()),
                        AssistantContent::Thinking(_) => {}
                    }
                }
                let joined = text.join("\n");
                if !joined.trim().is_empty() {
                    summary = joined;
                }
            }
            AgentMessage::ToolResult(result) => {
                if result.is_error {
                    continue;
                }
                let text = result
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        holt_core::ai::types::BlockContent::Text(text) => Some(text.text.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                results.push((result.tool_call_id.clone(), text));
            }
            _ => {}
        }
    }
    let mut research = Vec::new();
    for (id, call) in calls {
        let relevant = matches!(
            call.name.as_str(),
            "read" | "ls" | "grep" | "read_chat" | "web_fetch" | "web_search"
        );
        if !relevant {
            continue;
        }
        let Some((_, result)) = results.iter().find(|(call_id, _)| call_id == &id) else {
            continue;
        };
        if result.trim().is_empty() {
            continue;
        }
        let (output_excerpt, output_truncated) = excerpt(result, EXCERPT_LIMIT / 2);
        research.push(ReviewResearch {
            reference: format!("research:{id}"),
            tool: call.name,
            input_summary: call.input,
            output_excerpt,
            output_truncated,
        });
        if research.len() >= 24 {
            break;
        }
    }
    (research, summary.chars().take(1200).collect())
}

fn classify_verdict(verdict: Verdict) -> (String, bool, bool) {
    match verdict {
        Verdict::Passed => ("passed".into(), true, false),
        Verdict::Failed => ("failed".into(), false, true),
        Verdict::Unverified => ("unverified".into(), false, false),
    }
}

fn gap_message(gap: &EvidenceGap) -> String {
    match gap {
        EvidenceGap::NoBeforeSide { path } => {
            format!("no trustworthy before-side for {}", path.display())
        }
        EvidenceGap::NoAfterSide { path } => {
            format!(
                "the after-side could not be kept in full for {}",
                path.display()
            )
        }
        EvidenceGap::TruncatedOutput => "a command's output capture was truncated".into(),
        EvidenceGap::Unattributed => "an operation has no attributable conversation or run".into(),
        EvidenceGap::MixedWrites { paths } => format!(
            "another conversation wrote the same path inside the command window: {}",
            paths
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// Build the review input for `task` at the current run. Strictly
/// read-only; collects only this task's evidence owner and its own History.
pub(crate) fn build(
    runtime: &AgentRuntime,
    root_chat_id: &str,
    collection: &TaskCollection,
    task: &ChatTask,
    run_id: &str,
    _cwd: &Path,
) -> Result<ReviewInput, String> {
    let store = EvidenceStore::open(&runtime.data_dir, root_chat_id)?;
    let owner = format!("task-{}", task.task_id);
    let ops: Vec<OpEvidence> = store
        .ops(&owner)
        .into_iter()
        .filter(|op| op.source.task_id.as_deref() == Some(task.task_id.as_str()))
        .collect();
    let history = collection.task_history(&task.task_id).unwrap_or_default();
    let (research, summary) = collect_research(&history);
    let supplements: Vec<String> = task
        .inbox
        .iter()
        .filter_map(|input| {
            collection
                .input_payload(&task.task_id, &input.input_id)
                .ok()
                .flatten()
        })
        .map(|payload| excerpt(&payload, 600).0)
        .collect();

    // Only paths this task actually changed are "related" to its verdict;
    // a command window's known-version snapshot covers the whole shared
    // workspace and includes files another task touched, which must not
    // make this task's passing test stale.
    let task_paths: HashSet<PathBuf> = ops
        .iter()
        .flat_map(|op| op.files.iter().map(|file| file.path.clone()))
        .collect();
    let mut gaps: Vec<String> = Vec::new();
    let mut failed_tests: Vec<String> = Vec::new();
    let mut stale_files: Vec<PathBuf> = Vec::new();
    let mut file_versions: Vec<(PathBuf, ContentVersion)> = Vec::new();
    let mut valid_refs: BTreeSet<String> = BTreeSet::new();
    let mut changes: Vec<ReviewChange> = Vec::new();
    let mut commands: Vec<ReviewCommand> = Vec::new();
    let mut change_by_path: HashMap<PathBuf, usize> = HashMap::new();

    for op in &ops {
        valid_refs.insert(op.id.clone());
        // The call id is a stable alias authors/model can cite; the run id
        // still binds the report's evidence pointer to this run.
        valid_refs.insert(op.call_id.clone());
        for gap in &op.gaps {
            gaps.push(format!("{}: {}", op.id, gap_message(gap)));
        }
        let current_run = op.source.run_id.as_deref() == Some(run_id);
        for file in &op.files {
            let current_disk = disk_version(&file.path);
            file_versions.push((file.path.clone(), current_disk.clone()));
            let stale = current_disk != file.after;
            let diff_excerpt = file.diff.as_deref().and_then(|id| {
                store.get(id).ok().map(|bytes| {
                    let text = String::from_utf8_lossy(&bytes);
                    let (text, _) = excerpt(&text, EXCERPT_LIMIT);
                    text
                })
            });
            let diff_truncated = file.diff.as_deref().is_some_and(|id| {
                store.get(id).ok().is_some_and(|bytes| {
                    String::from_utf8_lossy(&bytes).chars().count() > EXCERPT_LIMIT
                })
            });
            let change = ReviewChange {
                path: file.path.clone(),
                op_id: op.id.clone(),
                run_id: op.source.run_id.clone().unwrap_or_default(),
                current_run,
                before: file.before.clone(),
                after: file.after.clone(),
                current_disk,
                stale,
                diff_excerpt,
                diff_truncated,
            };
            // Keep the LATEST evidence per path: a rework's newer write
            // supersedes its own older before/after pair, while an external
            // edit still mismatches the latest after-version.
            if let Some(index) = change_by_path.get(&file.path).copied() {
                changes[index] = change;
            } else {
                let index = changes.len();
                change_by_path.insert(file.path.clone(), index);
                changes.push(change);
            }
        }
        if let Some(command) = &op.command {
            let base_verdict = op.verdict();
            let (output_excerpt, output_truncated) =
                output_excerpt(&store, command.output.as_deref());
            let mut command_stale = Vec::new();
            for digest in &command.file_versions {
                if !task_paths.contains(&digest.path) {
                    continue;
                }
                let current = disk_version(&digest.path);
                file_versions.push((digest.path.clone(), current.clone()));
                if current != digest.version {
                    command_stale.push(digest.path.clone());
                }
            }
            let verdict = if base_verdict == Verdict::Passed && !command_stale.is_empty() {
                Verdict::Unverified
            } else {
                base_verdict
            };
            let (verdict_word, passed, failed) = classify_verdict(verdict);
            commands.push(ReviewCommand {
                op_id: op.id.clone(),
                run_id: op.source.run_id.clone().unwrap_or_default(),
                current_run,
                command: command.command.clone(),
                exit_code: command.exit_code,
                verdict: verdict_word,
                passed,
                failed,
                resolved: false,
                stale_files: command_stale,
                output_excerpt,
                output_truncated,
            });
        }
    }

    // Resolve per-command history: only the newest run of each command
    // speaks for the current work. An earlier failure superseded by a later
    // pass stays in the list with `resolved: true` (the prior-failure / fix
    // relationship); a latest failure, stale coverage, or unverified result
    // still blocks approval with its concrete reason.
    for index in 0..commands.len() {
        let command_name = commands[index].command.clone();
        let latest = commands
            .iter()
            .rposition(|other| other.command == command_name)
            .unwrap_or(index);
        if latest != index {
            commands[index].resolved = true;
        }
    }
    for command in &commands {
        if command.resolved {
            continue;
        }
        for path in &command.stale_files {
            if !stale_files.contains(path) {
                stale_files.push(path.clone());
            }
        }
        if command.failed {
            let detail = command
                .output_excerpt
                .as_deref()
                .map(|text| {
                    text.lines()
                        .filter(|line| {
                            let lower = line.to_lowercase();
                            lower.contains("fail")
                                || lower.contains("error")
                                || lower.contains("assert")
                        })
                        .take(3)
                        .collect::<Vec<_>>()
                        .join(" | ")
                })
                .filter(|detail| !detail.is_empty())
                .unwrap_or_else(|| "command exited non-zero".into());
            failed_tests.push(format!("`{}`: {detail}", command.command));
        }
    }
    for change in &changes {
        if change.stale && !stale_files.contains(&change.path) {
            stale_files.push(change.path.clone());
        }
    }

    if task.access == TaskAccess::Development && !changes.is_empty() && commands.is_empty() {
        gaps.push(
            "no test results are recorded for these changes (a test environment or test command \
             is missing)"
                .into(),
        );
    }
    if task.access == TaskAccess::Investigation && research.is_empty() {
        gaps.push("the investigation holds no completed research tool results".into());
    }
    if changes.is_empty() && commands.is_empty() && research.is_empty() {
        gaps.push("no verifiable evidence exists for this work".into());
    }
    // Dedupe gap strings while keeping order.
    let mut seen_gaps = HashSet::new();
    gaps.retain(|gap| seen_gaps.insert(gap.clone()));

    let prior_reviews: Vec<PriorReview> = collection
        .reports_for_task(&task.task_id)
        .into_iter()
        .filter(|report| {
            matches!(
                report.verdict,
                ReportVerdict::Rework | ReportVerdict::NeedsUser
            )
        })
        .take(4)
        .map(|report| PriorReview {
            report_id: report.report_id,
            attempt: task.attempt,
            revision: report.revision,
            verdict: report.verdict,
            effect: report.effect.chars().take(400).collect(),
            unmet: report.unmet,
            resolved_now: failed_tests.is_empty() && stale_files.is_empty(),
        })
        .collect();

    for research_item in &research {
        valid_refs.insert(research_item.reference.clone());
    }
    let mut input = ReviewInput {
        task_id: task.task_id.clone(),
        title: task.title.clone(),
        objective: task.objective.clone(),
        criteria: task.criteria.clone(),
        access: task.access,
        managed: task.managed,
        revision: task.revision,
        run_id: run_id.to_string(),
        evidence_digest: String::new(),
        changes,
        commands,
        research,
        gaps,
        failed_tests,
        stale_files,
        prior_reviews,
        supplements,
        executor_summary_clue: summary,
        truncated: false,
        file_versions,
        valid_refs,
    };
    let serialized = serde_json::to_string(&input).unwrap_or_default();
    if serialized.chars().count() > MATERIAL_LIMIT {
        input.truncated = true;
        input.gaps.push(format!(
            "review material exceeded {MATERIAL_LIMIT} characters and was limited"
        ));
        if let Some(last) = input.changes.last_mut()
            && let Some(diff) = last.diff_excerpt.take()
        {
            let (cut, _) = excerpt(&diff, EXCERPT_LIMIT / 4);
            last.diff_excerpt = Some(cut);
            last.diff_truncated = true;
        }
        for command in &mut input.commands {
            if let Some(output) = command.output_excerpt.take() {
                let (cut, _) = excerpt(&output, EXCERPT_LIMIT / 4);
                command.output_excerpt = Some(cut);
                command.output_truncated = true;
            }
        }
    }
    input.evidence_digest = digest_input(&input);
    Ok(input)
}

fn digest_input(input: &ReviewInput) -> String {
    // Clone without the digest field's old value by serializing a stable
    // view of the material + current file versions.
    #[derive(Serialize)]
    struct Payload<'a> {
        task_id: &'a str,
        revision: u32,
        run_id: &'a str,
        objective: &'a str,
        criteria: &'a [String],
        changes: &'a [ReviewChange],
        commands: &'a [ReviewCommand],
        research: &'a [ReviewResearch],
        gaps: &'a [String],
        file_versions: Vec<(String, ContentVersion)>,
    }
    let payload = Payload {
        task_id: &input.task_id,
        revision: input.revision,
        run_id: &input.run_id,
        objective: &input.objective,
        criteria: &input.criteria,
        changes: &input.changes,
        commands: &input.commands,
        research: &input.research,
        gaps: &input.gaps,
        file_versions: input
            .file_versions
            .iter()
            .map(|(path, version)| (path.display().to_string(), version.clone()))
            .collect(),
    };
    let bytes = serde_json::to_vec(&payload).unwrap_or_default();
    let digest = Sha256::digest(&bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Render the bounded package for the review model prompt. The JSON block
/// carries every field the model needs; the engine re-validates every
/// reference and version on commit.
pub(crate) fn render_prompt(input: &ReviewInput) -> String {
    let mut text = String::from(
        "Independently verify the following managed work. The executor's summary is only a \
leading clue, never proof. Judge each acceptance criterion against the actual changes, the \
recorded commands with their current file versions, and the completed research results. \
A diffTruncated/outputTruncated flag marks a bounded prompt excerpt, not omitted evidence; \
inspect the complete current file with read/grep when an excerpt is insufficient, and use the \
recorded command exit status and explicit gaps to judge evidence completeness. Return strict \
JSON only.\n\n",
    );
    if let Ok(json) = serde_json::to_string_pretty(input) {
        text.push_str(&json);
    }
    text
}

/// The exact match verdict the model's JSON parsed into (task 35/36).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ParsedVerdict {
    Approve {
        reason: String,
        summary: String,
        limits: Vec<String>,
        evidence_refs: Vec<String>,
    },
    Rework {
        reason: String,
        unmet: Vec<String>,
        summary: String,
        limits: Vec<String>,
        evidence_refs: Vec<String>,
    },
    NeedsUser {
        reason: String,
        unmet: Vec<String>,
        summary: String,
        limits: Vec<String>,
        evidence_refs: Vec<String>,
    },
}

#[derive(serde::Deserialize)]
struct RawVerdict {
    verdict: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    unmet: Vec<String>,
    #[serde(default, rename = "evidenceRefs")]
    evidence_refs: Vec<String>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    limits: Vec<String>,
}

/// Parse and validate the review model's strict JSON answer, including
/// evidence-reference applicability (a fabricated ref rejects the whole
/// verdict). Empty, malformed, unknown, or unreferenced answers fail.
pub(crate) fn parse_and_validate(text: &str, input: &ReviewInput) -> Result<ParsedVerdict, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("the review returned an empty verdict".into());
    }
    let json_text = extract_json_object(trimmed)
        .ok_or_else(|| "the review answer was not a JSON verdict object".to_string())?;
    let raw: RawVerdict = serde_json::from_str(&json_text)
        .map_err(|error| format!("the review verdict could not be parsed: {error}"))?;
    let verdict = raw
        .verdict
        .as_deref()
        .map(|value| value.trim().to_lowercase())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "the review verdict was empty".to_string())?;
    let reason = raw.reason.unwrap_or_default().trim().to_string();
    let mut unmet: Vec<String> = raw
        .unmet
        .into_iter()
        .map(|item| item.trim().to_string())
        .filter(|item| !item.is_empty())
        .collect();
    let summary = raw.summary.unwrap_or_default().trim().to_string();
    let limits: Vec<String> = raw
        .limits
        .into_iter()
        .map(|item| item.trim().to_string())
        .filter(|item| !item.is_empty())
        .collect();
    let evidence_refs: Vec<String> = raw
        .evidence_refs
        .into_iter()
        .map(|reference| reference.trim().to_string())
        .filter(|reference| !reference.is_empty())
        .collect();
    for reference in &evidence_refs {
        if !input.valid_evidence_refs().contains(reference) {
            return Err(format!(
                "the review cited evidence {reference:?}, which is not part of this task's \
                 review material"
            ));
        }
    }
    match verdict.as_str() {
        "approve" | "approved" | "pass" | "passed" => {
            if let Some(blocker) = input.approval_blocker() {
                return Err(format!("approve cannot take effect while {blocker}"));
            }
            if evidence_refs.is_empty() {
                return Err(
                    "an approve verdict must cite at least one applicable evidence reference"
                        .into(),
                );
            }
            Ok(ParsedVerdict::Approve {
                reason,
                summary,
                limits,
                evidence_refs,
            })
        }
        "rework" | "revise" => {
            if reason.is_empty() && unmet.is_empty() {
                return Err("a rework verdict needs the defect or unmet criterion named".into());
            }
            if unmet.is_empty() && !reason.is_empty() {
                unmet.push(reason.clone());
            }
            Ok(ParsedVerdict::Rework {
                reason,
                unmet,
                summary,
                limits,
                evidence_refs,
            })
        }
        "needsuser" | "needs_user" | "needs-user" | "wait" | "pending" => {
            if reason.is_empty() {
                return Err("a needs-user verdict needs its reason".into());
            }
            Ok(ParsedVerdict::NeedsUser {
                reason,
                unmet,
                summary,
                limits,
                evidence_refs,
            })
        }
        other => Err(format!("unknown review verdict {other:?}")),
    }
}

fn extract_json_object(text: &str) -> Option<String> {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(text)
        && value.is_object()
    {
        return Some(text.to_string());
    }
    // A model may wrap the object in a fenced block or brief prose; take
    // the first balanced brace span that parses as a JSON object.
    let start = text.find('{')?;
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (offset, byte) in bytes[start..].iter().enumerate() {
        let ch = *byte as char;
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    let candidate = &text[start..start + offset + 1];
                    if serde_json::from_str::<serde_json::Value>(candidate)
                        .ok()
                        .is_some_and(|value| value.is_object())
                    {
                        return Some(candidate.to_string());
                    }
                    return None;
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::orchestration::evidence::{
        CommandEvidence, EvidenceSource, FileDigest, FileEvidence,
    };
    use crate::orchestration::writes::hash;
    use holt_proto::{TaskCreator, TaskSeed, TaskSource};

    fn seed(access: TaskAccess) -> TaskSeed {
        TaskSeed {
            title: "Task".into(),
            source: TaskSource::Root,
            source_revision: 0,
            created_by: TaskCreator::MainAgent,
            access,
            managed: true,
            objective: "Implement the feature".into(),
            criteria: vec!["Tests pass".into()],
            depends_on: vec![],
        }
    }

    fn source(task_id: &str, run_id: &str) -> EvidenceSource {
        EvidenceSource {
            root_chat_id: Some("chat-1".into()),
            task_id: Some(task_id.into()),
            run_id: Some(run_id.into()),
            child_doc_id: None,
        }
    }

    /// Construct a small real engine runtime through the fixture helpers so
    /// the test drives the actual evidence store and collection.
    fn fixture_engine(fixture: &crate::test_rpc::Fixture) -> crate::LocalEngine {
        let provider = crate::test_rpc::ScriptedProvider::new(vec![]);
        fixture.engine(&provider)
    }

    #[tokio::test]
    async fn orchestration_review_input_failed_claim_missing_test_and_stale_edits_are_specific_gaps()
     {
        let fixture = crate::test_rpc::Fixture::new();
        let engine = fixture_engine(&fixture);
        crate::test_rpc::setup_chat(&engine, "chat-1").await;
        let runtime = &engine.service.runtime;
        let collection = runtime.task_collection("chat-1").unwrap();
        let task = collection
            .create_task(seed(TaskAccess::Development), b"")
            .unwrap();
        let run_id = "run-1";
        collection
            .apply_task_action(
                &task.task_id,
                crate::orchestration::model::TaskAction::Queue,
            )
            .unwrap();
        collection
            .apply_task_action(
                &task.task_id,
                crate::orchestration::model::TaskAction::BeginRun {
                    run_id: run_id.into(),
                },
            )
            .unwrap();
        let store = EvidenceStore::open(fixture.data_dir.path(), "chat-1").unwrap();
        let path = fixture.project_dir.path().join("src.txt");
        std::fs::write(&path, "after\n").unwrap();
        let (before_hash, after_hash) = (hash(b"before\n"), hash(b"after\n"));
        let diff_id = store.put(b"--- a\n+++ b\n-before\n+after\n").unwrap();
        let output_id = store.put(b"test result: FAILED. failing_case\n").unwrap();
        // Failed test recorded against the current file.
        let mut failed_op = OpEvidence::new(source(&task.task_id, run_id), "c1", "bash");
        failed_op.command = Some(CommandEvidence {
            command: "cargo test".into(),
            exit_code: Some(1),
            output: Some(output_id),
            file_versions: vec![FileDigest {
                path: path.clone(),
                version: ContentVersion::Present {
                    hash: after_hash.clone(),
                    len: 6,
                },
            }],
        });
        store.record(&failed_op).unwrap();
        // Changed file evidence.
        let mut change = OpEvidence::new(source(&task.task_id, run_id), "w1", "write");
        change.files.push(FileEvidence {
            path: path.clone(),
            before: ContentVersion::Present {
                hash: before_hash,
                len: 7,
            },
            after: ContentVersion::Present {
                hash: after_hash,
                len: 6,
            },
            diff: Some(diff_id),
        });
        store.record(&change).unwrap();

        let input = build(
            runtime,
            "chat-1",
            &collection,
            &task,
            run_id,
            fixture.project_dir.path(),
        )
        .unwrap();
        assert!(!input.failed_tests.is_empty(), "{input:?}");
        assert!(
            input.failed_tests[0].contains("cargo test"),
            "the failed command is named: {:?}",
            input.failed_tests
        );
        assert!(!input.commands[0].passed && input.commands[0].failed);
        let blocker = input
            .approval_blocker()
            .expect("failed test blocks approval");
        assert!(blocker.contains("test failure"), "{blocker}");
        let verdict = parse_and_validate(
            &format!(
                "{{\"verdict\":\"approve\",\"evidenceRefs\":[\"{}\"]}}",
                failed_op.id
            ),
            &input,
        );
        assert!(verdict.is_err(), "approve was allowed past a failed test");

        // The same task with no test command at all names the missing test
        // environment.
        let no_test = collection
            .create_task(seed(TaskAccess::Development), b"")
            .unwrap();
        collection
            .apply_task_action(
                &no_test.task_id,
                crate::orchestration::model::TaskAction::Queue,
            )
            .unwrap();
        collection
            .apply_task_action(
                &no_test.task_id,
                crate::orchestration::model::TaskAction::BeginRun {
                    run_id: "run-2".into(),
                },
            )
            .unwrap();
        let mut only_change = OpEvidence::new(source(&no_test.task_id, "run-2"), "w2", "write");
        only_change.files.push(FileEvidence {
            path: path.clone(),
            before: ContentVersion::Present {
                hash: hash(b"before\n"),
                len: 7,
            },
            after: ContentVersion::Present {
                hash: hash(b"after\n"),
                len: 6,
            },
            diff: Some(store.put(b"diff").unwrap()),
        });
        store.record(&only_change).unwrap();
        let no_test_input = build(
            runtime,
            "chat-1",
            &collection,
            &no_test,
            "run-2",
            fixture.project_dir.path(),
        )
        .unwrap();
        assert!(
            no_test_input
                .gaps
                .iter()
                .any(|gap| gap.contains("no test results")),
            "{:?}",
            no_test_input.gaps
        );

        // Editing the file after the evidence makes the previous conclusion
        // stale and names the file specifically.
        std::fs::write(&path, "edited later\n").unwrap();
        let stale = build(
            runtime,
            "chat-1",
            &collection,
            &task,
            run_id,
            fixture.project_dir.path(),
        )
        .unwrap();
        assert!(
            stale
                .stale_files
                .iter()
                .any(|stale_path| stale_path == &path),
            "the later edit is named: {:?}",
            stale.stale_files
        );
        assert!(
            stale.approval_blocker().is_some(),
            "{:?}",
            stale.approval_blocker()
        );
        assert!(stale.stale_files.contains(&path));
    }

    #[tokio::test]
    async fn orchestration_review_input_non_git_writes_and_research_are_verifiable_and_forged_refs_are_refused()
     {
        let fixture = crate::test_rpc::Fixture::new();
        let engine = fixture_engine(&fixture);
        crate::test_rpc::setup_chat(&engine, "chat-1").await;
        let runtime = &engine.service.runtime;
        let collection = runtime.task_collection("chat-1").unwrap();
        let task = collection
            .create_task(seed(TaskAccess::Investigation), b"")
            .unwrap();
        collection
            .apply_task_action(
                &task.task_id,
                crate::orchestration::model::TaskAction::Queue,
            )
            .unwrap();
        collection
            .apply_task_action(
                &task.task_id,
                crate::orchestration::model::TaskAction::BeginRun {
                    run_id: "run-research".into(),
                },
            )
            .unwrap();
        // A completed read tool call/result is the research basis.
        use holt_core::ai::types::{
            AssistantMessage, BlockContent, TextContent, ToolCall, ToolResultMessage,
        };
        let mut assistant = AssistantMessage::default();
        assistant.content.push(AssistantContent::ToolCall(ToolCall {
            id: "call-read".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "src/lib.rs"})
                .as_object()
                .cloned()
                .unwrap(),
            ..Default::default()
        }));
        collection
            .append_task_history(&task.task_id, &AgentMessage::Assistant(Box::new(assistant)))
            .unwrap();
        let result = ToolResultMessage {
            tool_call_id: "call-read".into(),
            tool_name: "read".into(),
            content: vec![BlockContent::Text(TextContent {
                text: "fn answer() -> u32 { 42 }".into(),
                ..Default::default()
            })],
            ..Default::default()
        };
        collection
            .append_task_history(&task.task_id, &AgentMessage::ToolResult(Box::new(result)))
            .unwrap();
        let input = build(
            runtime,
            "chat-1",
            &collection,
            &task,
            "run-research",
            fixture.project_dir.path(),
        )
        .unwrap();
        assert_eq!(input.research.len(), 1, "{:?}", input.research);
        assert!(
            input.approval_blocker().is_none(),
            "{:?}",
            input.approval_blocker()
        );
        assert!(input.valid_evidence_refs().contains("research:call-read"));
        // A fabricated citation rejects the verdict even when the rest is
        // valid; a real research reference parses.
        let forged = parse_and_validate(
            "{\"verdict\":\"approve\",\"evidenceRefs\":[\"made-up-evidence\"]}",
            &input,
        );
        assert!(forged.is_err(), "forged evidence reference was accepted");
        let genuine = parse_and_validate(
            "{\"verdict\":\"approve\",\"evidenceRefs\":[\"research:call-read\"],\"summary\":\"verified\"}",
            &input,
        )
        .unwrap();
        assert!(matches!(genuine, ParsedVerdict::Approve { .. }));

        // No evidence at all cannot approve, and the summary never leaks
        // another discussion's text.
        let empty_task = collection
            .create_task(seed(TaskAccess::Development), b"")
            .unwrap();
        let empty_input = build(
            runtime,
            "chat-1",
            &collection,
            &empty_task,
            "run-empty",
            fixture.project_dir.path(),
        )
        .unwrap();
        assert!(empty_input.approval_blocker().is_some());
        let rendered = render_prompt(&input);
        assert!(!rendered.contains("independent discussion secret"));
    }

    #[tokio::test]
    async fn orchestration_review_input_long_prompt_excerpts_do_not_block_a_valid_verdict() {
        let fixture = crate::test_rpc::Fixture::new();
        let engine = fixture_engine(&fixture);
        crate::test_rpc::setup_chat(&engine, "chat-1").await;
        let runtime = &engine.service.runtime;
        let collection = runtime.task_collection("chat-1").unwrap();
        let task = collection
            .create_task(seed(TaskAccess::Development), b"")
            .unwrap();
        let run_id = "run-long-excerpts";
        collection
            .apply_task_action(
                &task.task_id,
                crate::orchestration::model::TaskAction::Queue,
            )
            .unwrap();
        collection
            .apply_task_action(
                &task.task_id,
                crate::orchestration::model::TaskAction::BeginRun {
                    run_id: run_id.into(),
                },
            )
            .unwrap();

        let store = EvidenceStore::open(fixture.data_dir.path(), "chat-1").unwrap();
        let path = fixture.project_dir.path().join("long.txt");
        let before = "before\n";
        let after = format!("{}\n", "a complete line of reviewed content\n".repeat(70));
        std::fs::write(&path, &after).unwrap();
        let after_version = ContentVersion::Present {
            hash: hash(after.as_bytes()),
            len: after.len() as u64,
        };
        let diff = format!("--- a/long.txt\n+++ b/long.txt\n-{before}\n+{after}");
        assert!(diff.chars().count() > EXCERPT_LIMIT);
        let mut change = OpEvidence::new(source(&task.task_id, run_id), "w-long", "write");
        change.files.push(FileEvidence {
            path: path.clone(),
            before: ContentVersion::Present {
                hash: hash(before.as_bytes()),
                len: before.len() as u64,
            },
            after: after_version.clone(),
            diff: Some(store.put(diff.as_bytes()).unwrap()),
        });
        store.record(&change).unwrap();

        let output = "test suite passed\n".repeat(150);
        assert!(output.chars().count() > EXCERPT_LIMIT);
        let mut command = OpEvidence::new(source(&task.task_id, run_id), "b-long", "bash");
        command.command = Some(CommandEvidence {
            command: "cargo test".into(),
            exit_code: Some(0),
            output: Some(store.put(output.as_bytes()).unwrap()),
            file_versions: vec![FileDigest {
                path,
                version: after_version,
            }],
        });
        store.record(&command).unwrap();

        let input = build(
            runtime,
            "chat-1",
            &collection,
            &task,
            run_id,
            fixture.project_dir.path(),
        )
        .unwrap();
        assert!(input.changes[0].diff_truncated);
        assert!(input.commands[0].output_truncated);
        assert!(input.commands[0].passed);
        assert!(
            !input.truncated,
            "prompt excerpts must not be confused with omitted evidence"
        );
        assert_eq!(
            input.approval_blocker(),
            None,
            "complete evidence with long excerpts must be reviewable"
        );
        let verdict = parse_and_validate(
            &format!(
                "{{\"verdict\":\"approve\",\"evidenceRefs\":[\"{}\"]}}",
                command.id
            ),
            &input,
        )
        .unwrap();
        assert!(matches!(verdict, ParsedVerdict::Approve { .. }));
    }

    #[test]
    fn collect_research_skips_errored_tool_results() {
        use holt_core::ai::types::{
            AssistantMessage, BlockContent, TextContent, ToolCall, ToolResultMessage,
        };
        let messages = vec![
            AgentMessage::Assistant(Box::new(AssistantMessage {
                content: vec![AssistantContent::ToolCall(ToolCall {
                    content_type: holt_core::ai::types::TypeToolCall,
                    id: "call-err".into(),
                    name: "read".into(),
                    arguments: serde_json::json!({"path": "missing.txt"})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                    thought_signature: None,
                    namespace: None,
                })],
                ..Default::default()
            })),
            AgentMessage::ToolResult(Box::new(ToolResultMessage {
                tool_call_id: "call-err".into(),
                tool_name: "read".into(),
                content: vec![BlockContent::Text(TextContent {
                    text: "No such file or directory".into(),
                    ..Default::default()
                })],
                is_error: true,
                ..Default::default()
            })),
        ];
        let (research, _) = collect_research(&messages);
        assert!(
            research.is_empty(),
            "errored tool results must not become research evidence: {research:?}"
        );
    }
}
