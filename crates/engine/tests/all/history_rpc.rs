//! Handle-seam tests for History persistence (ADR-history-is-a-separate-persisted-record, spec tickets 02
//! and 03): the model-facing record survives a restart (a fresh engine
//! assembled on the same data dir), each message lands on disk as it
//! completes (a crash mid-Turn keeps completed tool calls), the record
//! dies with the chat, and interrupted or errored Turns leave a History
//! the provider can always accept.

use crate::common;

use common::{ScriptedProvider, ScriptedReply};
use holt_core::ai::types::{Message, StopReason};
use holt_rpc::{RpcService as _, methods};

/// Whether the chat's damaged History was set aside (a timestamped
/// `.corrupt` sibling in the history dir).
fn quarantined(fixture: &common::Fixture) -> bool {
    fixture
        .data_dir
        .path()
        .join("history")
        .read_dir()
        .map(|entries| {
            entries.flatten().any(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                name.starts_with("chat-1.jsonl.") && name.ends_with(".corrupt")
            })
        })
        .unwrap_or(false)
}

#[tokio::test]
async fn the_history_survives_a_restart_and_feeds_the_next_turn() {
    let fixture = common::Fixture::new();
    std::fs::write(fixture.project_dir.path().join("notes.txt"), "disk notes\n").unwrap();
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::tool_call("call-1", "read", serde_json::json!({ "path": "notes.txt" })),
        ScriptedReply::text("first reply"),
        ScriptedReply::text("second reply"),
        ScriptedReply::text("third reply"),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    let (_, mut sessions) = common::subscribe(&engine, "chat-1").await;

    // Turn one: a prompt, a tool round-trip, a closing reply. The first
    // request starts from an empty History — no file, no error.
    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "read the notes").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
    assert_eq!(
        common::summarize(&provider.requests()[0].messages),
        ["user:read the notes"]
    );

    // Turn two on the same engine: the in-memory carry-over.
    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "and again").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;

    // Restart: a fresh engine on the same data dir. The third Turn's first
    // request must carry everything — both prompts, both replies, and the
    // tool call with its result — replayed from the History file.
    drop(engine);
    let engine = fixture.engine(&provider);
    let (_, mut sessions) = common::subscribe(&engine, "chat-1").await;
    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "third prompt").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;

    let requests = provider.requests();
    let restarted = common::summarize(&requests[3].messages);
    assert_eq!(restarted.len(), 7);
    assert_eq!(restarted[0], "user:read the notes");
    assert_eq!(restarted[1], "assistant:toolcall:call-1");
    assert!(
        restarted[2].starts_with("toolresult:call-1:"),
        "unexpected tool result: {}",
        restarted[2]
    );
    assert!(restarted[2].contains("disk notes"));
    assert_eq!(restarted[3], "assistant:text:first reply");
    assert_eq!(restarted[4], "user:and again");
    assert_eq!(restarted[5], "assistant:text:second reply");
    assert_eq!(restarted[6], "user:third prompt");
}

/// The transcript log's write granularity (ADR-transcript-append-only-log-per-chat-lock): one line per
/// completed unit — never per stream tick. A turn of [tool_call, text]
/// persists the run entry exactly at its completion boundaries (message
/// end, tool resolution, message end, settle) plus the admitted user
/// entry — six lines total, header included. A regression to per-publish
/// whole-file rewrites shows up here as either a missing `.jsonl` or a
/// ballooning line count.
#[tokio::test]
async fn the_transcript_log_writes_one_line_per_completed_unit() {
    let fixture = common::Fixture::new();
    std::fs::write(fixture.project_dir.path().join("notes.txt"), "disk notes\n").unwrap();
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::tool_call("call-1", "read", serde_json::json!({ "path": "notes.txt" })),
        ScriptedReply::text("the answer"),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    let (_, mut sessions) = common::subscribe(&engine, "chat-1").await;
    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "read the notes").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;

    let log =
        std::fs::read_to_string(fixture.data_dir.path().join("transcripts/chat-1.jsonl")).unwrap();
    let lines: Vec<&str> = log.lines().collect();
    // header + user entry + the run entry at its four boundaries
    assert_eq!(lines.len(), 6, "unexpected log:\n{log}");
    assert!(lines[0].contains("\"version\":1"));
    assert!(lines[1].contains("message-m"), "the user entry lands first");
    let run_lines = lines[2..].to_vec();
    // Every boundary re-appends the SAME entry id (upsert, not new rows).
    let ids: Vec<String> = run_lines
        .iter()
        .map(|line| {
            serde_json::from_str::<serde_json::Value>(line).unwrap()["entry"]["id"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect::<Vec<_>>();
    assert_eq!(ids.len(), 4);
    assert!(ids.windows(2).all(|pair| pair[0] == pair[1]));
    // The final line is the terminal shape: the run settled complete.
    assert!(lines[5].contains("\"status\":\"complete\""));
    // Replay collapses the upserts into one entry beside the user row.
    let snapshot = common::transcript_snapshot(&engine, "chat-1").await;
    let entries = snapshot["reset"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    let user_id = entries[0]["id"].as_str().unwrap();
    let run_id = entries[1]["id"].as_str().unwrap();
    assert_ne!(user_id, run_id);
    assert_eq!(entries[1]["status"].as_str(), Some("complete"));
}

/// A crash mid-Turn loses no completed tool result, and the Turn resumes
/// right after it (ADR-turns-resume-from-an-intent-journal): the finished
/// read is replayed from the record, never run again.
#[tokio::test]
async fn a_crash_mid_turn_resumes_after_its_last_completed_tool_result() {
    let fixture = common::Fixture::new();
    std::fs::write(
        fixture.project_dir.path().join("notes.txt"),
        "survivor content\n",
    )
    .unwrap();
    // Tool call, then a stream that never terminates: the Turn hangs after
    // the read completed — the window a force-quit hits.
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::tool_call("call-9", "read", serde_json::json!({ "path": "notes.txt" })),
        ScriptedReply::Silent,
        ScriptedReply::text("post-crash reply"),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;

    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "read before the crash").await;
    // The second request only happens AFTER the tool result was appended —
    // wait for it, then kill the "process".
    common::wait_for_requests(&provider, 2).await;
    drop(engine);
    std::fs::write(fixture.project_dir.path().join("notes.txt"), "changed\n").unwrap();

    // A fresh engine resumes the Turn from the record: the tool call and
    // its result are there even though the Turn never ended.
    let engine = fixture.engine(&provider);
    common::wait_for_transcript(&engine, "chat-1", "post-crash reply").await;
    common::wait_for_chat_status(&engine, "chat-1", "idle").await;

    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    let summary = common::summarize(&requests[2].messages);
    assert_eq!(summary.len(), 3, "{summary:?}");
    assert_eq!(summary[0], "user:read before the crash");
    assert_eq!(summary[1], "assistant:toolcall:call-9");
    assert!(
        summary[2].starts_with("toolresult:call-9:"),
        "{}",
        summary[2]
    );
    assert!(summary[2].contains("survivor content"));
}

/// ADR-turns-resume-from-an-intent-journal: a call the gate lets through
/// is journaled before it runs — its intent line lands ahead of its result.
#[tokio::test]
async fn a_tool_call_is_journaled_before_its_result() {
    let fixture = common::Fixture::new();
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::tool_call(
            "call-1",
            "bash",
            serde_json::json!({ "command": "echo hi" }),
        ),
        ScriptedReply::text("done"),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_ungated_chat(&engine, "chat-1").await;
    let (_, mut sessions) = common::subscribe(&engine, "chat-1").await;
    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "say hi").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;

    let text =
        std::fs::read_to_string(fixture.data_dir.path().join("history/chat-1.jsonl")).unwrap();
    let kinds: Vec<String> = text
        .lines()
        .skip(1)
        .map(|line| {
            let value: serde_json::Value = serde_json::from_str(line).unwrap();
            match value["kind"].as_str().unwrap() {
                "message" => value["entry"]["role"].as_str().unwrap().to_string(),
                kind => format!(
                    "{kind}:{}",
                    value["entry"]["toolCallId"].as_str().unwrap_or("")
                ),
            }
        })
        .collect();
    assert_eq!(
        kinds,
        [
            "user",
            "assistant",
            "toolIntent:call-1",
            "toolResult",
            "assistant"
        ],
        "{text}"
    );
}

#[tokio::test]
async fn deleting_a_chat_removes_its_history_file() {
    let fixture = common::Fixture::new();
    let provider = ScriptedProvider::new(vec![ScriptedReply::text("reply")]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    let (_, mut sessions) = common::subscribe(&engine, "chat-1").await;

    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "hello").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
    let history_file = fixture.data_dir.path().join("history/chat-1.jsonl");
    assert!(history_file.exists(), "the run left no History file");

    engine
        .handle(
            methods::MUTATE,
            serde_json::json!({ "op": "deleteChat", "chatId": "chat-1" }),
        )
        .await
        .unwrap();
    assert!(!history_file.exists());
}

#[tokio::test]
async fn a_path_hostile_chat_id_cannot_be_durably_enqueued() {
    let fixture = common::Fixture::new();
    let provider = ScriptedProvider::new(vec![ScriptedReply::text("reply")]);
    let engine = fixture.engine(&provider);
    engine
        .handle(
            methods::SAVE_PROVIDER_KEY,
            serde_json::json!({ "providerId": "openai", "key": "not-a-real-key" }),
        )
        .await
        .unwrap();
    engine
        .handle(
            methods::MUTATE,
            serde_json::json!({ "op": "createChat", "chatId": "../escape" }),
        )
        .await
        .unwrap();
    let error = engine.handle(methods::QUEUE_COMMAND, serde_json::json!({"chatId":"../escape","command":{
        "kind":"run","messageId":"m","request":{"prompt":"hello","provider":"openai","model":"openai/gpt-5.4","cwd":fixture.cwd()}
    }})).await.err().expect("unsafe path must fail admission");
    assert!(error.to_string().contains("invalid chatId"));
    assert!(provider.requests().is_empty());

    // No History (and no transcript) escaped the data dir, matching the
    // Transcript's behavior for hostile ids.
    assert!(!fixture.data_dir.path().join("escape.jsonl").exists());
    let dir_listing = std::fs::read_dir(fixture.data_dir.path().join("history"))
        .map(|entries| entries.filter_map(Result::ok).collect::<Vec<_>>())
        .unwrap_or_default();
    assert!(
        dir_listing.is_empty(),
        "unexpected history files: {:?}",
        dir_listing
    );
}

#[tokio::test]
async fn an_interrupted_turn_leaves_an_honest_record() {
    let fixture = common::Fixture::new();
    // The stream cut after a tool call had streamed but before it could
    // run — the "interrupt before the tool runs" shape.
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::aborted_with_tool_calls(
            "i was about to ",
            vec![common::tool_call(
                "call-7",
                "bash",
                serde_json::json!({ "command": "sleep 30" }),
            )],
        ),
        ScriptedReply::text("steered elsewhere"),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_ungated_chat(&engine, "chat-1").await;
    let (mut transcript, mut sessions) = common::subscribe(&engine, "chat-1").await;

    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "please tidy up").await;
    // The Transcript keeps the interrupted Turn's existing rendering: the
    // partial text and the abort error.
    common::wait_for_transcript_text(&mut transcript, "Request was aborted").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "errored").await;

    // The next Turn's request: the assistant message with the tool call
    // (as a NORMAL end — no aborted stop reason) and holt's synthetic
    // interrupted result, not upstream's "No result provided".
    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "actually, don't").await;
    engine
        .handle(
            methods::CONTINUE_MESSAGE_QUEUE,
            serde_json::json!({"chatId":"chat-1"}),
        )
        .await
        .unwrap();
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
    let requests = provider.requests();
    let next = &requests[1].messages;
    let summary = common::summarize(next);
    assert_eq!(summary[0], "user:please tidy up");
    assert_eq!(summary[1], "assistant:text:i was about to +toolcall:call-7");
    assert!(
        summary[2].starts_with("toolresult:call-7:"),
        "{}",
        summary[2]
    );
    assert_eq!(summary[3], "user:actually, don't");
    let assistant_stops: Vec<StopReason> = next
        .iter()
        .filter_map(|message| match message {
            Message::Assistant(assistant) => Some(assistant.stop_reason),
            _ => None,
        })
        .collect();
    assert_eq!(assistant_stops, [StopReason::Stop]);
    let serialized = serde_json::to_string(next).unwrap();
    assert!(!serialized.contains("No result provided"));
    assert!(serialized.contains("interrupted by the user"));
}

#[tokio::test]
async fn an_errored_turn_keeps_the_prompt_and_drops_the_failed_answer() {
    let fixture = common::Fixture::new();
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::Failed("provider exploded".into()),
        ScriptedReply::text("retry worked"),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    let (mut transcript, mut sessions) = common::subscribe(&engine, "chat-1").await;

    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "try this").await;
    common::wait_for_transcript_text(&mut transcript, "provider exploded").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "errored").await;

    // "try again" without retyping: the prompt is still in the model's
    // memory; the failed answer is not.
    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "try again").await;
    engine
        .handle(
            methods::CONTINUE_MESSAGE_QUEUE,
            serde_json::json!({"chatId":"chat-1"}),
        )
        .await
        .unwrap();
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
    let requests = provider.requests();
    assert_eq!(
        common::summarize(&requests[1].messages),
        ["user:try this", "user:try again"]
    );
}

#[tokio::test]
async fn a_truncated_history_tail_opens_clean_and_repairs() {
    let fixture = common::Fixture::new();
    std::fs::write(fixture.project_dir.path().join("notes.txt"), "tail notes\n").unwrap();
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::tool_call("call-1", "read", serde_json::json!({ "path": "notes.txt" })),
        ScriptedReply::text("the final reply"),
        ScriptedReply::text("after the truncation"),
        ScriptedReply::text("after the second restart"),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    let (_, mut sessions) = common::subscribe(&engine, "chat-1").await;
    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "leave a full record").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;

    // Cut the file's last line mid-JSON — the crash-mid-append shape.
    let history_file = fixture.data_dir.path().join("history/chat-1.jsonl");
    let bytes = std::fs::read(&history_file).unwrap();
    let cut = bytes.len() - 20;
    std::fs::write(&history_file, &bytes[..cut]).unwrap();

    // A fresh engine opens the chat; the truncated entry is absent and the
    // invariant holds for the next request.
    drop(engine);
    let engine = fixture.engine(&provider);
    let (_, mut sessions) = common::subscribe(&engine, "chat-1").await;
    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "after the truncation").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
    let requests = provider.requests();
    let summary = common::summarize(&requests[2].messages);
    assert_eq!(summary[0], "user:leave a full record");
    assert_eq!(summary[1], "assistant:toolcall:call-1");
    assert!(
        summary[2].starts_with("toolresult:call-1:"),
        "{}",
        summary[2]
    );
    // The truncated closing reply is gone; the new prompt follows.
    assert_eq!(summary[3], "user:after the truncation");

    drop(engine);
    let engine = fixture.engine(&provider);
    let (_, mut sessions) = common::subscribe(&engine, "chat-1").await;
    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "remember the new turn").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
    let requests = provider.requests();
    let reloaded = common::summarize(&requests[3].messages);
    assert_eq!(reloaded[3], "user:after the truncation");
    assert_eq!(reloaded[4], "assistant:text:after the truncation");
    assert_eq!(reloaded[5], "user:remember the new turn");
}

#[tokio::test]
async fn a_load_time_repair_stays_next_to_its_call_across_a_second_restart() {
    let fixture = common::Fixture::new();
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::tool_call(
            "call-1",
            "bash",
            serde_json::json!({ "command": "echo hi" }),
        ),
        ScriptedReply::Silent,
        ScriptedReply::text("resumed reply"),
        ScriptedReply::text("after the second restart"),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_ungated_chat(&engine, "chat-1").await;
    let _ = common::subscribe(&engine, "chat-1").await;
    // The tool-call message lands; the run hangs on the next request —
    // kill it there, then cut the tool result off the file so the record
    // ends on a dangling call (the crash-before-the-result shape).
    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "crash me").await;
    common::wait_for_requests(&provider, 2).await;
    drop(engine);
    let history_file = fixture.data_dir.path().join("history/chat-1.jsonl");
    let text = std::fs::read_to_string(&history_file).unwrap();
    let kept: Vec<&str> = text
        .lines()
        .filter(|line| !line.contains("\"toolResult\""))
        .collect();
    std::fs::write(&history_file, format!("{}\n", kept.join("\n"))).unwrap();

    // Restart 1: the load-time repair answers call-1 and the Turn resumes
    // on top of it.
    let engine = fixture.engine(&provider);
    let (mut transcript, mut sessions) = common::subscribe(&engine, "chat-1").await;
    common::wait_for_transcript_text(&mut transcript, "resumed reply").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
    drop(engine);

    // Restart 2: the synthetic result is still right after its call, not
    // re-derived at the tail behind the resumed reply — and there is
    // exactly one of it.
    let engine = fixture.engine(&provider);
    let (_, mut sessions) = common::subscribe(&engine, "chat-1").await;
    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "second restart").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
    let requests = provider.requests();
    assert_eq!(requests.len(), 4);
    let summary = common::summarize(&requests.last().unwrap().messages);
    assert_eq!(summary[0], "user:crash me");
    assert_eq!(summary[1], "assistant:toolcall:call-1");
    assert!(
        summary[2].starts_with("toolresult:call-1:"),
        "{}",
        summary[2]
    );
    // The bash call was journaled before it ran, so the restart's repair
    // says it may have partly run — not that it never executed.
    assert!(
        summary[2].contains("Holt restarted while the \"bash\" tool call was running"),
        "{}",
        summary[2]
    );
    assert_eq!(summary[3], "assistant:text:resumed reply");
    assert_eq!(summary[4], "user:second restart");
    assert_eq!(summary.len(), 5);
    let serialized = serde_json::to_string(&requests.last().unwrap().messages).unwrap();
    assert!(!serialized.contains("No result provided"));
}

#[tokio::test]
async fn a_legacy_chat_opens_with_one_persisted_notice_and_a_fresh_memory() {
    let fixture = common::Fixture::new();
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::text("legacy-era reply"),
        ScriptedReply::text("post-notice reply"),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    let (_, mut sessions) = common::subscribe(&engine, "chat-1").await;
    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "before the feature").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;

    // A transcript with no History beside it — the pre-feature shape.
    std::fs::remove_file(fixture.data_dir.path().join("history/chat-1.jsonl")).unwrap();
    drop(engine);

    // The chat opens normally, the Transcript ends with the notice, and the
    // model's memory starts after it.
    let engine = fixture.engine(&provider);
    let opening = common::transcript_snapshot(&engine, "chat-1").await;
    let opening = opening.to_string();
    assert!(
        opening.contains("before holt saved the model's conversation"),
        "no legacy notice in the opening frame: {opening}"
    );
    let (_, mut sessions) = common::subscribe(&engine, "chat-1").await;
    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "hello again").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
    assert_eq!(
        common::summarize(&provider.requests()[1].messages),
        ["user:hello again"]
    );

    // The notice persists — reopening replays it exactly once, never a
    // second copy.
    drop(engine);
    let engine = fixture.engine(&provider);
    let reopened = common::transcript_snapshot(&engine, "chat-1").await;
    let reopened = reopened.to_string();
    assert_eq!(
        reopened
            .matches("before holt saved the model's conversation")
            .count(),
        1,
        "legacy notice not persisted exactly once: {reopened}"
    );
}

#[tokio::test]
async fn a_damaged_history_is_quarantined_with_the_reason_on_the_notice() {
    let fixture = common::Fixture::new();
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::text("first reply"),
        ScriptedReply::text("starts over"),
    ]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    let (_, mut sessions) = common::subscribe(&engine, "chat-1").await;
    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "leave a record").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;

    // A garbage header — one bad file must not lock the chat or the app.
    let history_file = fixture.data_dir.path().join("history/chat-1.jsonl");
    std::fs::write(&history_file, "definitely not a header\n").unwrap();
    drop(engine);

    let engine = fixture.engine(&provider);
    let opening = common::transcript_snapshot(&engine, "chat-1").await;
    let opening = opening.to_string();
    assert!(
        opening.contains("could not be read"),
        "no damaged-file notice in the opening frame: {opening}"
    );
    // Set aside, never overwritten or deleted.
    assert!(quarantined(&fixture), "no quarantined history file");
    assert!(!history_file.exists());

    // A new History starts on the next Turn: the request carries only the
    // new prompt, and the file exists again.
    let (_, mut sessions) = common::subscribe(&engine, "chat-1").await;
    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "start over").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
    assert_eq!(
        common::summarize(&provider.requests()[1].messages),
        ["user:start over"]
    );
    assert!(history_file.exists());
}

#[tokio::test]
async fn an_unknown_history_version_is_quarantined_like_a_damaged_file() {
    let fixture = common::Fixture::new();
    let provider = ScriptedProvider::new(vec![ScriptedReply::text("reply")]);
    let engine = fixture.engine(&provider);
    common::setup_chat(&engine, "chat-1").await;
    let (_, mut sessions) = common::subscribe(&engine, "chat-1").await;
    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "leave a record").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;

    let history_file = fixture.data_dir.path().join("history/chat-1.jsonl");
    std::fs::write(&history_file, "{\"version\":99}\n").unwrap();
    drop(engine);

    let engine = fixture.engine(&provider);
    let opening = common::transcript_snapshot(&engine, "chat-1").await;
    let opening = opening.to_string();
    assert!(
        opening.contains("could not be read"),
        "no damaged-file notice in the opening frame: {opening}"
    );
    assert!(
        opening.contains("unknown history format version 99"),
        "{opening}"
    );
    assert!(quarantined(&fixture), "no quarantined history file");
}

/// The same approved command and failure travel through all three modes.
#[cfg(unix)]
#[tokio::test]
async fn output_filter_preserves_transcript_and_recovery() {
    for mode in ["off", "shadow", "on"] {
        check_output_filter(mode).await;
    }
}

#[cfg(unix)]
async fn check_output_filter(mode: &str) {
    use holt_core::{agent::harness::compaction::serialize_conversation, ai::types::BlockContent};
    use holt_engine::{EngineConfig, LocalEngine};
    use serde_json::json;
    use std::{fs, os::unix::fs::PermissionsExt};

    async fn stats(engine: &LocalEngine) -> serde_json::Value {
        let holt_rpc::RpcReply::Value(result) = engine
            .handle(methods::GET_OUTPUT_FILTER_SETTINGS, json!({}))
            .await
            .unwrap()
        else {
            panic!()
        };
        result
    }
    let fixture = common::Fixture::new();
    let shell = fixture.project_dir.path().join("test-shell");
    fs::write(&shell, r#"#!/bin/sh
[ "$2" = "cargo test --lib" ] || exit 77
printf '\nrunning 101 tests\n'
i=0
while [ "$i" -lt 100 ]; do
    printf 'test example::long_test_name_%s ... ok\n' "$i"
    i=$((i + 1))
done
printf 'test broken ... FAILED\n\nfailures:\n\n---- broken stdout ----\nassertion failed at src/lib.rs:17\n\nfailures:\n    broken\n\ntest result: FAILED. 100 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n\n'
printf 'error: test failed, to rerun pass --lib\n' >&2
exit 101
"#).unwrap();
    fs::set_permissions(&shell, fs::Permissions::from_mode(0o700)).unwrap();
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::tool_call(
            "run-tests",
            "bash",
            serde_json::json!({"command":"cargo test --lib"}),
        ),
        ScriptedReply::text("reported"),
    ]);
    let engine = LocalEngine::assemble(&EngineConfig {
        data_dir: fixture.data_dir.path().to_owned(),
        personal_skills_dir: Some(fixture.personal_dir.path().to_owned()),
        stream_fn: Some(provider.stream_fn()),
        search_backend_resolver: None,
        clock: None,
        exec_shell: Some(shell.to_string_lossy().into_owned()),
    })
    .unwrap();
    if mode != "off" {
        engine
            .handle(methods::SAVE_OUTPUT_FILTER_SETTINGS, json!({"mode":mode}))
            .await
            .unwrap();
    }
    assert!(
        engine
            .handle(
                methods::SAVE_OUTPUT_FILTER_SETTINGS,
                json!({"mode":"invalid"})
            )
            .await
            .is_err()
    );
    assert_eq!(stats(&engine).await["settings"]["mode"], mode);
    common::setup_ungated_chat(&engine, "chat-1").await;
    let (_, mut sessions) = common::subscribe(&engine, "chat-1").await;
    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "check tests").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
    let requests = provider.requests();
    let messages = &requests[1].messages;
    let Message::ToolResult(result) = messages.last().unwrap() else {
        panic!()
    };
    assert!(result.is_error);
    assert_eq!(result.tool_call_id, "run-tests");
    let BlockContent::Text(block) = &result.content[0] else {
        panic!()
    };
    let report = &block.text;
    assert!(
        report.contains("assertion failed at src/lib.rs:17"),
        "{report}"
    );
    assert!(report.ends_with("Command exited with code 101"));
    let snapshot = common::transcript_snapshot(&engine, "chat-1").await;
    let part = snapshot["reset"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|entry| entry["parts"].as_array().unwrap())
        .find(|part| part["id"] == "run-tests")
        .unwrap();
    let original = part["output"].as_str().unwrap();
    assert!(original.contains("long_test_name_99"));
    let logs = fixture.data_dir.path().join("tool-output/chat-1");
    let snapshot = stats(&engine).await;
    if mode == "off" {
        assert_eq!(snapshot["shadow"], json!({}));
        assert_eq!(snapshot["on"], json!({}));
    } else {
        let row = &snapshot[mode]["cargo"];
        assert_eq!(row["calls"], 1);
        assert_eq!(row["matched"], 1);
        assert!(row["outputTokens"].as_u64().unwrap() < row["originalTokens"].as_u64().unwrap());
    }
    if mode != "on" {
        assert_eq!(report, original);
        assert!(!logs.exists());
        assert!(!serialize_conversation(messages).contains("assertion failed at src/lib.rs:17"));
        return;
    }
    assert!(!report.contains("long_test_name"));
    assert!(serialize_conversation(messages).contains("assertion failed at src/lib.rs:17"));
    let path = report
        .split_once("Use read for full output: ")
        .unwrap()
        .1
        .split_once("]\n")
        .unwrap()
        .0;
    assert_eq!(fs::read_to_string(path).unwrap(), original);

    drop(sessions);
    drop(engine);
    let addressed = format!("@{}", path.replace("/chat-1/", "/chat-1/../chat-1/"));
    let reader = ScriptedProvider::new(vec![
        ScriptedReply::tool_call("read-log", "read", json!({"path":addressed})),
        ScriptedReply::text("checked"),
        ScriptedReply::tool_call("shadow-read", "read", json!({"path":path})),
        ScriptedReply::text("checked"),
    ]);
    let engine = fixture.engine(&reader);
    let (_, mut sessions) = common::subscribe(&engine, "chat-1").await;
    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "check names").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
    let requests = reader.requests();
    assert!(
        requests[0].messages.iter().any(
            |m| matches!(m, Message::ToolResult(r) if r.content == result.content && r.is_error)
        )
    );
    let Message::ToolResult(read) = requests[1].messages.last().unwrap() else {
        panic!()
    };
    let BlockContent::Text(body) = &read.content[0] else {
        panic!()
    };
    assert!(
        !read.is_error && body.text.contains("long_test_name_99"),
        "{}",
        body.text
    );
    let snapshot = stats(&engine).await;
    assert_eq!(snapshot["settings"]["mode"], "on");
    assert_eq!(snapshot["readbacks"], 1);
    assert_eq!(snapshot["on"], json!({}));
    engine
        .handle(
            methods::SAVE_OUTPUT_FILTER_SETTINGS,
            json!({"mode":"shadow"}),
        )
        .await
        .unwrap();
    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "check again").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
    assert!(
        matches!(reader.requests().last().unwrap().messages.last(), Some(Message::ToolResult(r)) if !r.is_error && r.tool_call_id == "shadow-read")
    );
    assert_eq!(stats(&engine).await["readbacks"], 1);
    engine
        .handle(
            methods::MUTATE,
            serde_json::json!({"op":"deleteChat","chatId":"chat-1"}),
        )
        .await
        .unwrap();
    assert!(!logs.exists());
}

#[tokio::test]
async fn output_filter_groups_native_search_and_listing_without_changing_reads() {
    use holt_core::ai::types::BlockContent;
    use serde_json::json;

    let fixture = common::Fixture::new();
    let name = "long_example_component_00.txt";
    let raw = (1..=40)
        .map(|i| format!("needle {i}\n"))
        .collect::<String>();
    for i in 0..40 {
        let path = fixture
            .project_dir
            .path()
            .join(format!("long_example_component_{i:02}.txt"));
        std::fs::write(path, if i == 0 { &raw } else { "" }).unwrap();
    }
    let provider = ScriptedProvider::new(vec![
        ScriptedReply::tool_call("matches", "grep", json!({"pattern":"needle"})),
        ScriptedReply::tool_call("listing", "ls", json!({"path":"."})),
        ScriptedReply::tool_call("source", "read", json!({"path":name})),
        ScriptedReply::text("done"),
    ]);
    let engine = fixture.engine(&provider);
    engine
        .handle(methods::SAVE_OUTPUT_FILTER_SETTINGS, json!({"mode":"on"}))
        .await
        .unwrap();
    common::setup_ungated_chat(&engine, "chat-1").await;
    let (_, mut sessions) = common::subscribe(&engine, "chat-1").await;
    common::run_prompt(&engine, "chat-1", &fixture.cwd(), "search").await;
    common::wait_for_session_status(&mut sessions, "chat-1", "idle").await;
    let requests = provider.requests();
    let results = requests
        .last()
        .unwrap()
        .messages
        .iter()
        .filter_map(|m| {
            let Message::ToolResult(result) = m else {
                return None;
            };
            assert!(!result.is_error, "{result:?}");
            let BlockContent::Text(block) = &result.content[0] else {
                panic!()
            };
            Some(block.text.as_str())
        })
        .collect::<Vec<_>>();
    assert_eq!(results.len(), 3);
    assert!(results[0].starts_with("[Compact output."), "{}", results[0]);
    assert!(results[1].starts_with("[Compact output."), "{}", results[1]);
    assert!(results[0].contains(name));
    assert!(results[1].contains("long_example_component_"));
    for i in 1..=40 {
        assert!(results[0].contains(&format!("  {i}:needle {i}")));
        assert!(results[1].contains(&format!("  {:02}.txt", i - 1)));
    }
    assert!(!results[2].contains("[Compact output."));
    assert!(results[2].contains("needle 40"));
}
