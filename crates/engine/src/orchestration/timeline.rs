//! The main-chat timeline (dynamic-orchestration §3.4, task 31): ordered
//! busy-time exchanges and published task reports stored beside the task
//! collection, consumed into the main model's History only at a complete
//! turn boundary through one monotonic cursor.
//!
//! Records are written independently while the main Turn keeps running;
//! absorption waits at the first still-pending record so intake order is
//! preserved (a late query answer never lets a later record jump ahead).
//! Each absorbed message carries a hidden stable marker, so a replay after
//! a crash or reconnect skips records already in History and never
//! duplicates a consumption.

use holt_core::agent::types::AgentMessage;
use holt_core::ai::types::{
    AssistantContent, AssistantMessage, RoleUser, TextContent, UserContent, UserMessage,
};
use holt_rpc::orchestration::{
    TimelineAction, TimelineRecord, TimelineRecordKind, TimelineRecordStatus,
};
use sha2::{Digest, Sha256};

use crate::agent::{AgentRuntime, ChatRuntime};
use crate::orchestration::store::{NewTimelineRecord, StoreError, TaskCollection};

/// The stable timeline id for one ordinary send's requestId. Path-safe ids
/// read directly; anything else is hashed so an id never shapes a path.
pub(crate) fn busy_record_id(request_id: &str) -> String {
    if crate::store::id_is_path_safe(request_id) {
        return format!("reply-{request_id}");
    }
    let digest = Sha256::digest(request_id.as_bytes());
    let hash: String = digest.iter().take(12).map(|b| format!("{b:02x}")).collect();
    format!("reply-{hash}")
}

/// The stable timeline id for a task's report at one revision/attempt.
pub(crate) fn report_record_id(task_id: &str, revision: u32, attempt: u32) -> String {
    format!("report-{task_id}-r{revision}-a{attempt}")
}

pub(crate) fn marker(record_id: &str) -> String {
    format!("<!-- holt-timeline:{record_id} -->")
}

fn record_marker(record: &TimelineRecord) -> String {
    if record.status == TimelineRecordStatus::Failed {
        format!("<!-- holt-timeline:{}:failed -->", record.id)
    } else {
        marker(&record.id)
    }
}

fn merge_actions(existing: &mut Vec<TimelineAction>, incoming: Vec<TimelineAction>) {
    for action in incoming {
        let duplicate = existing.iter().any(|prior| {
            prior.tool == action.tool
                && prior.task_id == action.task_id
                && ((action.request_id.is_some() && prior.request_id == action.request_id)
                    || (action.request_id.is_none() && prior.summary == action.summary))
        });
        if !duplicate {
            existing.push(action);
        }
    }
}

/// Begin (or return) the busy-time exchange record for a request. A retry
/// returns the same stable row; a retry of a failed record is reset later
/// by the caller when it actually starts again.
pub(crate) fn begin_busy_record(
    collection: &TaskCollection,
    request_id: &str,
    request: &holt_proto::RunRequest,
    at: i64,
) -> Result<TimelineRecord, StoreError> {
    collection.begin_timeline_record(NewTimelineRecord {
        id: busy_record_id(request_id),
        kind: TimelineRecordKind::BusyReply,
        request_id: Some(request_id.to_string()),
        task_id: None,
        report_id: None,
        prompt: Some(request.prompt.clone()),
        supersedes: None,
        retry_of: None,
        at,
        visible: true,
        request: Some(request.clone()),
    })
}

pub(crate) fn mark_busy_pending(
    collection: &TaskCollection,
    record_id: &str,
) -> Result<TimelineRecord, StoreError> {
    collection.update_timeline_record_with_requeue(record_id, true, |record| {
        record.status = TimelineRecordStatus::Pending;
        record.error = None;
        record.error_kind = None;
    })
}

pub(crate) fn complete_busy_record(
    collection: &TaskCollection,
    record_id: &str,
    answer: &str,
    actions: Vec<TimelineAction>,
) -> Result<TimelineRecord, StoreError> {
    collection.update_timeline_record_with_requeue(record_id, true, |record| {
        // A stopped/superseded row is final: a late reply never overwrites
        // a newer record or revives one cancelled by the user.
        if record.status == TimelineRecordStatus::Superseded {
            return;
        }
        record.status = TimelineRecordStatus::Completed;
        record.answer = Some(answer.to_string());
        merge_actions(&mut record.actions, actions);
        record.error = None;
        record.error_kind = None;
    })
}

pub(crate) fn fail_busy_record(
    collection: &TaskCollection,
    record_id: &str,
    error: &str,
    kind: &str,
    actions: Vec<TimelineAction>,
) -> Result<TimelineRecord, StoreError> {
    collection.update_timeline_record(record_id, |record| {
        if record.status == TimelineRecordStatus::Superseded {
            return;
        }
        record.status = TimelineRecordStatus::Failed;
        merge_actions(&mut record.actions, actions);
        record.error = Some(error.chars().take(1000).collect());
        record.error_kind = Some(kind.to_string());
    })
}

/// Mark an older busy record superseded by a correction (a new record
/// naming it in `supersedes`). A late completion of the older record is
/// refused by the status check above.
#[allow(dead_code)]
pub(crate) fn supersede_record(
    collection: &TaskCollection,
    old_id: &str,
) -> Result<(), StoreError> {
    collection.update_timeline_record(old_id, |record| {
        record.status = TimelineRecordStatus::Superseded;
    })?;
    Ok(())
}

/// The records the next main request may absorb, in intake order, stopping
/// before the first still-pending record. Records already past the cursor
/// whose marker is in History are reconciled without re-appending.
pub(crate) fn absorbable_records(
    collection: &TaskCollection,
    history: &[AgentMessage],
) -> (Vec<TimelineRecord>, u64) {
    let cursor = collection.timeline_cursor();
    let mut records = Vec::new();
    let mut advance_to = cursor;
    let all = match collection.try_timeline_records() {
        Ok(all) => all,
        Err(error) => {
            tracing::warn!(
                target: "holt::orchestration",
                %error,
                "timeline bodies could not be read; holding main timeline cursor"
            );
            return (records, cursor);
        }
    };
    for record in all {
        if record.seq <= cursor {
            continue;
        }
        if record.status == TimelineRecordStatus::Pending {
            break;
        }
        let marker = record_marker(&record);
        let already_in_history = history
            .iter()
            .any(|message| message_text(message).is_some_and(|text| text.contains(&marker)));
        if already_in_history {
            advance_to = advance_to.max(record.seq);
            continue;
        }
        advance_to = advance_to.max(record.seq);
        records.push(record);
    }
    (records, advance_to)
}

fn message_text(message: &AgentMessage) -> Option<String> {
    match message {
        AgentMessage::User(user) => Some(user.content.text()),
        AgentMessage::Assistant(assistant) => Some(
            assistant
                .content
                .iter()
                .map(|block| match block {
                    AssistantContent::Text(text) => text.text.clone(),
                    _ => String::new(),
                })
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        _ => None,
    }
}

/// Convert one settled timeline record into the model-facing History
/// messages it contributes. Pure and deterministic: preview, side-chat
/// capture, and the real main request all call this one function, so their
/// order and wording never drift.
pub(crate) fn messages_for_record(record: &TimelineRecord) -> Vec<AgentMessage> {
    if record.status == TimelineRecordStatus::Superseded {
        return Vec::new();
    }
    let marker = record_marker(record);
    let timestamp = record.at;
    match record.kind {
        TimelineRecordKind::BusyReply => {
            let mut user = format!(
                "{marker}\n[Main-chat timeline · busy-time message]\n{}",
                record.prompt.clone().unwrap_or_default()
            );
            if let Some(old) = &record.supersedes {
                user.push_str(&format!(
                    "\n(Correction superseding the earlier busy-time exchange `{old}`.)"
                ));
            }
            if record.status == TimelineRecordStatus::Failed {
                user.push_str(&format!(
                    "\n(The busy-time answer failed: {}.)",
                    record.error.clone().unwrap_or_default()
                ));
            }
            let mut assistant_text = record.answer.clone().unwrap_or_default();
            if !record.actions.is_empty() {
                if !assistant_text.is_empty() {
                    assistant_text.push_str("\n\n");
                }
                assistant_text.push_str("Actions already executed (do not repeat them):");
                for action in &record.actions {
                    assistant_text.push_str(&format!("\n- `{}`: {}", action.tool, action.summary));
                    if let Some(task_id) = &action.task_id {
                        assistant_text.push_str(&format!(" (task `{task_id}`)"));
                    }
                }
            }
            if !record.unmet.is_empty() {
                assistant_text.push_str("\nUnmet:");
                for item in &record.unmet {
                    assistant_text.push_str(&format!("\n- {item}"));
                }
            }
            let mut messages = vec![AgentMessage::User(UserMessage {
                role: RoleUser,
                timestamp,
                content: UserContent::Text(user),
            })];
            if !assistant_text.trim().is_empty() {
                messages.push(AgentMessage::Assistant(Box::new(AssistantMessage {
                    content: vec![AssistantContent::Text(TextContent {
                        text: assistant_text,
                        ..Default::default()
                    })],
                    timestamp,
                    ..Default::default()
                })));
            }
            messages
        }
        TimelineRecordKind::TaskReport | TimelineRecordKind::OverallCheck => {
            let mut text = format!(
                "{marker}\n[Main-chat timeline · {}]\n{}",
                if record.kind == TimelineRecordKind::OverallCheck {
                    "overall check report"
                } else {
                    "task report"
                },
                record.answer.clone().unwrap_or_default()
            );
            if let Some(task_id) = &record.task_id {
                text.push_str(&format!("\nTask: `{task_id}`"));
            }
            if let Some(report_id) = &record.report_id {
                text.push_str(&format!("\nReport: `{report_id}`"));
            }
            if !record.actions.is_empty() {
                text.push_str("\nActions already executed (do not repeat them):");
                for action in &record.actions {
                    text.push_str(&format!("\n- `{}`: {}", action.tool, action.summary));
                }
            }
            if !record.unmet.is_empty() {
                text.push_str("\nUnmet:");
                for item in &record.unmet {
                    text.push_str(&format!("\n- {item}"));
                }
            }
            if !record.limits.is_empty() {
                text.push_str("\nLimits:");
                for item in &record.limits {
                    text.push_str(&format!("\n- {item}"));
                }
            }
            vec![AgentMessage::User(UserMessage {
                role: RoleUser,
                timestamp,
                content: UserContent::Text(text),
            })]
        }
    }
}

/// The messages of settled records not yet consumed, without advancing the
/// cursor — what the Context preview and a side-chat root capture include.
pub(crate) fn pending_messages(collection: &TaskCollection) -> Vec<AgentMessage> {
    let cursor = collection.timeline_cursor();
    let mut messages = Vec::new();
    let all = match collection.try_timeline_records() {
        Ok(all) => all,
        Err(error) => {
            tracing::warn!(
                target: "holt::orchestration",
                %error,
                "timeline bodies could not be read for pending messages"
            );
            return messages;
        }
    };
    for record in all {
        if record.seq <= cursor {
            continue;
        }
        if record.status == TimelineRecordStatus::Pending {
            break;
        }
        messages.extend(messages_for_record(&record));
    }
    messages
}

/// Absorb the settled timeline records into the main chat's History and
/// advance the cursor. Called by the main run at its start and at each
/// complete tool-round boundary (`prepare_next_turn`). Returns the newly
/// added messages in order. Persistence is per message, then the cursor
/// commit; a crash between the two is healed by the hidden marker scan on
/// the next start (no duplicate, no skipped pending record).
pub(crate) fn absorb_into_main(runtime: &AgentRuntime, chat: &ChatRuntime) -> Vec<AgentMessage> {
    if !chat.is_main() {
        return Vec::new();
    }
    let Some(collection) = runtime.existing_task_collection(&chat.chat_id) else {
        return Vec::new();
    };
    let history_snapshot = chat
        .history
        .read()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    let (records, advance_to) = absorbable_records(&collection, &history_snapshot);
    let mut added = Vec::new();
    let mut committed_cursor = collection.timeline_cursor();
    let mut append_failed = false;
    for record in records {
        let messages = messages_for_record(&record);
        if messages.is_empty() {
            committed_cursor = committed_cursor.max(record.seq);
            continue;
        }
        let mut persisted = Vec::with_capacity(messages.len());
        for message in messages {
            if let Err(error) = chat.try_append_history(message.clone()) {
                tracing::warn!(
                    target: "holt::orchestration",
                    chat_id = %chat.chat_id,
                    record_id = %record.id,
                    %error,
                    "holding main timeline cursor because history append failed"
                );
                append_failed = true;
                break;
            }
            persisted.push(message);
        }
        if !persisted.is_empty() {
            chat.history
                .write()
                .unwrap_or_else(|error| error.into_inner())
                .extend(persisted.iter().cloned());
            added.extend(persisted);
        }
        if append_failed {
            break;
        }
        committed_cursor = committed_cursor.max(record.seq);
    }
    let next_cursor = if append_failed {
        committed_cursor
    } else {
        advance_to
    };
    if next_cursor > collection.timeline_cursor()
        && let Err(error) = collection.advance_timeline_cursor(next_cursor)
    {
        tracing::warn!(
            target: "holt::orchestration",
            chat_id = %chat.chat_id,
            %error,
            "a main timeline cursor could not advance"
        );
    }
    added
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeline_busy_record_ids_are_stable_and_path_safe() {
        assert_eq!(busy_record_id("req-1"), "reply-req-1");
        assert!(crate::store::id_is_path_safe(&busy_record_id("a/b")));
        assert_eq!(busy_record_id("req-1"), busy_record_id("req-1"));
    }

    #[test]
    fn timeline_failed_busy_reply_keeps_actions_and_requeues_past_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let collection = TaskCollection::open(dir.path(), "chat-1").unwrap();
        let request = holt_proto::RunRequest {
            prompt: "status?".into(),
            provider: "openai".into(),
            model: "openai/gpt-5.4".into(),
            reasoning: None,
            model_options: serde_json::Map::new(),
            cwd: dir.path().display().to_string(),
            permission_mode: Default::default(),
            auto_approve: false,
            attachments: Vec::new(),
            worktree: None,
            workflow_requested: false,
        };
        let record = begin_busy_record(&collection, "req-1", &request, 10).unwrap();
        let action = TimelineAction {
            tool: "create_task".into(),
            summary: "created task-1".into(),
            task_id: Some("task-1".into()),
            request_id: Some("call-1".into()),
        };
        let failed = fail_busy_record(
            &collection,
            &record.id,
            "network down",
            "model",
            vec![action.clone()],
        )
        .unwrap();
        assert_eq!(failed.actions.len(), 1);
        assert_eq!(failed.actions[0].request_id.as_deref(), Some("call-1"));

        let failed_msgs = messages_for_record(&failed);
        collection.advance_timeline_cursor(failed.seq).unwrap();

        let retried = mark_busy_pending(&collection, &record.id).unwrap();
        assert!(
            retried.seq > collection.timeline_cursor(),
            "retried busy record stayed behind timeline_cursor"
        );
        let recovered =
            complete_busy_record(&collection, &record.id, "all good now", vec![action]).unwrap();
        assert_eq!(recovered.actions.len(), 1, "action should be deduplicated");
        let (pending, advance_to) = absorbable_records(&collection, &failed_msgs);
        assert_eq!(pending.len(), 1, "recovered answer must not be skipped");
        assert_eq!(pending[0].id, record.id);
        assert_eq!(advance_to, recovered.seq);
    }

    #[test]
    fn timeline_corrupt_body_holds_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let collection = TaskCollection::open(dir.path(), "chat-1").unwrap();
        let request = holt_proto::RunRequest {
            prompt: "hello".into(),
            provider: "openai".into(),
            model: "openai/gpt-5.4".into(),
            reasoning: None,
            model_options: serde_json::Map::new(),
            cwd: dir.path().display().to_string(),
            permission_mode: Default::default(),
            auto_approve: false,
            attachments: Vec::new(),
            worktree: None,
            workflow_requested: false,
        };
        let first = begin_busy_record(&collection, "req-1", &request, 10).unwrap();
        let second = begin_busy_record(&collection, "req-2", &request, 20).unwrap();
        complete_busy_record(&collection, &second.id, "later", Vec::new()).unwrap();
        let first_path = dir
            .path()
            .join("orchestration")
            .join("chat-1")
            .join("timeline")
            .join(format!("{}.json", first.id));
        std::fs::write(&first_path, b"{not json").unwrap();

        let (records, advance_to) = absorbable_records(&collection, &[]);
        assert!(records.is_empty());
        assert_eq!(advance_to, 0);
        assert!(pending_messages(&collection).is_empty());
    }
}
