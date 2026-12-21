//! Ordinary main-chat send routing (dynamic-orchestration §3.4; task 29).
//!
//! An ordinary send names a `requestId`. The first delivery records its
//! destination in the root chat's send records and — for the queue path —
//! receives it in the same queue critical section. A retry with the same
//! id and content replays that destination; the path chosen first stands
//! even if the chat's busy state changed since. The busy path is the
//! main agent's independent short reply (task 30); this slice records the
//! decision and never queues or steers it.
//!
//! Lock order: the chat's `queue` mutex is held across the send-record
//! lookup/write and the queue receive, so the collection's frame lock is
//! taken inside the queue guard. Nothing takes a queue lock while holding
//! the collection's frame. Background task drivers are not consulted: only
//! the main chat's execution channel makes the main channel busy.

// The internal receive entry is consumed by the SendChatMessage + busy-reply
// slice (task 30); no RPC calls it yet.
#![allow(dead_code)]

use std::sync::atomic::Ordering;

use holt_doc::MessageRole;
use holt_proto::{PendingKind, RunRequest};
use holt_rpc::RpcError;
use serde::{Deserialize, Serialize};

use crate::{
    EngineService,
    agent::ChatRuntime,
    orchestration::store::{SendDestination, SendRecord, StoreError},
    queue::Queue,
};

/// The acknowledgement an ordinary send returns: the message id (the
/// caller's requestId) and the one path it took.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SendReceipt {
    pub message_id: String,
    pub destination: SendDestination,
}

impl SendReceipt {
    fn new(request_id: &str, destination: SendDestination) -> Self {
        Self {
            message_id: request_id.to_string(),
            destination,
        }
    }
}

/// The fingerprint of an ordinary send's full input: every field of the
/// RunRequest participates, so reusing a requestId with altered content is
/// refused while a byte-identical retry replays the recorded route.
pub(crate) fn request_fingerprint(request: &RunRequest) -> String {
    let encoded = serde_json::to_string(request).expect("RunRequest serializes");
    crate::orchestration::store::payload_fingerprint(&encoded)
}

/// Whether a send that chose the queue path already landed: the queue's
/// durable accepted record or a persisted user transcript entry proves the
/// receiver took it. Checked before re-enqueueing so a lost receipt only
/// replays the receipt and never runs the message twice.
pub(crate) fn queue_accepted(chat: &ChatRuntime, queue: &Queue, request_id: &str) -> bool {
    if queue.has_accepted(request_id) {
        return true;
    }
    chat.transcript
        .read()
        .unwrap_or_else(|error| error.into_inner())
        .iter()
        .any(|entry| entry.id == request_id && entry.role == MessageRole::User)
}

/// Choose the one destination for a new ordinary send. Storage failures
/// and rewind protection stay on the original queue path so their existing
/// error and sweep rules are never bypassed; a settled paused queue keeps
/// the attended-send rule; otherwise only preparation, execution, or queued
/// work occupies the main channel. Background task runs do not enter this
/// decision.
pub(crate) fn choose_destination(queue: &Queue, preparing: bool) -> SendDestination {
    if queue.has_storage_failure() || queue.protected_by_rewind() {
        return SendDestination::Queue;
    }
    if queue.paused() && queue.idle() && !preparing {
        return SendDestination::Queue;
    }
    if preparing || !queue.idle() || queue.has_queued_work() {
        SendDestination::BusyReply
    } else {
        SendDestination::Queue
    }
}

impl EngineService {
    /// Receive one ordinary main-chat send under its `requestId` — the
    /// engine entry the future `SendChatMessage` RPC calls (§3.4). The
    /// route is persisted first and the queue path is received inside the
    /// same queue critical section; a failure after the route record keeps
    /// that record for retry, while a retry after the queue accepted only
    /// replays the receipt. A recorded busy-reply destination is returned
    /// without touching the queue (task 30 starts the reply).
    pub(crate) fn receive_ordinary_send(
        &self,
        chat_id: &str,
        request_id: &str,
        request: RunRequest,
    ) -> Result<SendReceipt, RpcError> {
        if request_id.trim().is_empty() || request.prompt.trim().is_empty() {
            return Err(RpcError::BadParams(
                "requestId and prompt must not be empty".into(),
            ));
        }
        let collection = self
            .runtime
            .task_collection(chat_id)
            .map_err(|error| RpcError::Failed(error.to_string()))?;
        let chat = self
            .runtime
            .live_chat(chat_id)
            .ok_or_else(|| RpcError::Failed(format!("chat {chat_id} is not registered")))?;
        let fingerprint = request_fingerprint(&request);
        let needs_worktree = request.worktree.clone();
        let (receipt, enqueued) = {
            let mut queue = chat.queue.lock().unwrap_or_else(|error| error.into_inner());
            if chat.is_removed() {
                return Err(RpcError::Failed("chat was deleted".into()));
            }
            if let Some(record) = collection.send_record(request_id) {
                if record.fingerprint != fingerprint {
                    return Err(RpcError::Failed(
                        StoreError::RequestConflict(request_id.to_string()).to_string(),
                    ));
                }
                if record.destination == SendDestination::Queue
                    && !queue_accepted(&chat, &queue, request_id)
                    && let Some(spec) = &needs_worktree
                {
                    drop(queue);
                    self.absorb_worktree_intent(&chat, spec)?;
                    queue = chat.queue.lock().unwrap_or_else(|error| error.into_inner());
                    if chat.is_removed() {
                        return Err(RpcError::Failed("chat was deleted".into()));
                    }
                }
                self.continue_recorded_send(&chat, &mut queue, request_id, request, &record)?
            } else {
                let preparing = chat.driver_running.load(Ordering::Acquire);
                let mut destination = choose_destination(&queue, preparing);
                if destination == SendDestination::Queue
                    && let Some(spec) = &needs_worktree
                {
                    // Persist worktree intent outside `queue` only for the
                    // queue path, never for a busy reply or rejected retry,
                    // then re-check destination under the lock.
                    drop(queue);
                    self.absorb_worktree_intent(&chat, spec)?;
                    queue = chat.queue.lock().unwrap_or_else(|error| error.into_inner());
                    if chat.is_removed() {
                        return Err(RpcError::Failed("chat was deleted".into()));
                    }
                    if let Some(record) = collection.send_record(request_id) {
                        if record.fingerprint != fingerprint {
                            return Err(RpcError::Failed(
                                StoreError::RequestConflict(request_id.to_string()).to_string(),
                            ));
                        }
                        return match self
                            .continue_recorded_send(&chat, &mut queue, request_id, request, &record)
                        {
                            Ok((receipt, enqueued)) => {
                                drop(queue);
                                if enqueued {
                                    self.kick_queue(chat);
                                }
                                Ok(receipt)
                            }
                            Err(error) => Err(error),
                        };
                    }
                    let preparing = chat.driver_running.load(Ordering::Acquire);
                    destination = choose_destination(&queue, preparing);
                }
                collection
                    .record_send(request_id, &fingerprint, destination)
                    .map_err(|error| RpcError::Failed(error.to_string()))?;
                match destination {
                    SendDestination::BusyReply => (
                        SendReceipt::new(request_id, SendDestination::BusyReply),
                        false,
                    ),
                    SendDestination::Queue => {
                        if queue_accepted(&chat, &queue, request_id) {
                            (SendReceipt::new(request_id, SendDestination::Queue), false)
                        } else {
                            let attended = Self::attended_send(&chat, &queue);
                            queue.enqueue(
                                request,
                                request_id.to_string(),
                                PendingKind::Ordinary,
                                None,
                                None,
                                attended,
                            )?;
                            (SendReceipt::new(request_id, SendDestination::Queue), true)
                        }
                    }
                }
            }
        };
        if enqueued {
            self.kick_queue(chat);
        }
        Ok(receipt)
    }

    /// Finish a send whose destination is already recorded: a retry keeps
    /// that path. The queue path either replays an accepted receipt or
    /// completes the receive that a previous failure left unconfirmed —
    /// never re-deciding between queue and busy reply.
    fn continue_recorded_send(
        &self,
        chat: &ChatRuntime,
        queue: &mut Queue,
        request_id: &str,
        request: RunRequest,
        record: &SendRecord,
    ) -> Result<(SendReceipt, bool), RpcError> {
        match record.destination {
            SendDestination::BusyReply => Ok((
                SendReceipt::new(request_id, SendDestination::BusyReply),
                false,
            )),
            SendDestination::Queue => {
                if queue_accepted(chat, queue, request_id) {
                    return Ok((SendReceipt::new(request_id, SendDestination::Queue), false));
                }
                let attended = Self::attended_send(chat, queue);
                queue.enqueue(
                    request,
                    request_id.to_string(),
                    PendingKind::Ordinary,
                    None,
                    None,
                    attended,
                )?;
                Ok((SendReceipt::new(request_id, SendDestination::Queue), true))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use holt_doc::{MessagePart, SessionMessageEntry};
    use holt_rpc::{RpcService as _, methods};
    use serde_json::json;
    use tokio::sync::Notify;

    use super::*;
    use crate::test_rpc::{Fixture, ScriptedProvider, ScriptedReply, wait_for_requests};

    const ROOT: &str = "chat-1";

    fn request(prompt: &str, cwd: &str) -> RunRequest {
        RunRequest {
            prompt: prompt.to_string(),
            provider: holt_proto::ProviderId("openai".into()),
            model: "openai/gpt-5.4".into(),
            reasoning: None,
            model_options: serde_json::Map::new(),
            cwd: cwd.to_string(),
            permission_mode: Default::default(),
            auto_approve: false,
            attachments: Vec::new(),
            worktree: None,
            workflow_requested: false,
        }
    }

    async fn wait_driver_idle(chat: &ChatRuntime) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while chat.driver_running.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("queue driver exits");
    }

    /// The state table §3.4 turns on: only preparation, execution, and
    /// queued work make the main channel busy. A settled paused queue keeps
    /// the attended-send path; storage failures and rewind protection stay
    /// on the original queue path instead of being bypassed by a reply.
    #[test]
    fn orchestration_send_routing_classifies_main_channel_states() {
        let dir = tempfile::tempdir().unwrap();
        let mut queue = Queue::load(dir.path(), ROOT);
        assert_eq!(choose_destination(&queue, false), SendDestination::Queue);
        assert_eq!(choose_destination(&queue, true), SendDestination::BusyReply);

        let req = request("queued work", "/tmp");
        queue
            .enqueue(
                req,
                "m-queued".into(),
                PendingKind::Ordinary,
                None,
                None,
                false,
            )
            .unwrap();
        assert_eq!(
            choose_destination(&queue, false),
            SendDestination::BusyReply
        );

        queue.pause(true).unwrap();
        assert_eq!(
            choose_destination(&queue, false),
            SendDestination::Queue,
            "a settled paused queue keeps the attended manual-send rule"
        );
        assert_eq!(
            choose_destination(&queue, true),
            SendDestination::BusyReply,
            "preparation still occupies a paused queue"
        );

        queue.pause(false).unwrap();
        queue.start("m-queued", 1).unwrap();
        assert_eq!(
            choose_destination(&queue, false),
            SendDestination::BusyReply,
            "an executing turn occupies the main channel"
        );
        queue.hold_for_rewind();
        assert_eq!(
            choose_destination(&queue, false),
            SendDestination::Queue,
            "rewind protection must not be bypassed"
        );
        queue.release_rewind_hold();

        let blocked_dir = tempfile::tempdir().unwrap();
        let mut blocked = Queue::load(blocked_dir.path(), ROOT);
        blocked.begin_rewind_apply();
        assert_eq!(choose_destination(&blocked, false), SendDestination::Queue);

        let corrupt_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(corrupt_dir.path().join("queues")).unwrap();
        std::fs::write(corrupt_dir.path().join("queues/chat-1.json"), "{").unwrap();
        let corrupt = Queue::load(corrupt_dir.path(), ROOT);
        assert!(corrupt.has_storage_failure());
        assert_eq!(
            choose_destination(&corrupt, true),
            SendDestination::Queue,
            "a storage failure keeps the existing queue error handling"
        );
    }

    /// AC: a send arriving while the driver is preparing (before the
    /// queue's admission checkpoint) and its repeated submission both pick
    /// the busy-reply path exactly once; once the channel is free the
    /// retry does not switch to the queue.
    #[tokio::test]
    async fn orchestration_send_routing_preparation_window_chooses_once() {
        let fixture = Fixture::new();
        let provider = ScriptedProvider::new(vec![]);
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        let chat = engine.service.runtime.chat(ROOT);
        let req = request("question while preparing", &fixture.cwd());

        chat.driver_running.store(true, Ordering::Release);
        let first = engine
            .service
            .receive_ordinary_send(ROOT, "req-preparing", req.clone())
            .unwrap();
        assert_eq!(
            first,
            SendReceipt {
                message_id: "req-preparing".into(),
                destination: SendDestination::BusyReply,
            }
        );
        {
            let queue = chat.queue.lock().unwrap();
            assert!(queue.snapshot().pending.is_empty());
            assert!(queue.started_message_id().is_none());
            assert!(!queue.has_accepted("req-preparing"));
        }

        // The channel is now free, but the recorded destination stands.
        chat.driver_running.store(false, Ordering::Release);
        let replay = engine
            .service
            .receive_ordinary_send(ROOT, "req-preparing", req.clone())
            .unwrap();
        assert_eq!(replay, first);
        {
            let queue = chat.queue.lock().unwrap();
            assert!(queue.snapshot().pending.is_empty());
            assert!(!queue.has_accepted("req-preparing"));
        }

        let collection = engine.service.runtime.task_collection(ROOT).unwrap();
        let record = collection.send_record("req-preparing").unwrap();
        assert_eq!(record.destination, SendDestination::BusyReply);
        assert_eq!(record.fingerprint, request_fingerprint(&req));

        // Same requestId with different input is refused, nothing changes.
        let error = engine
            .service
            .receive_ordinary_send(ROOT, "req-preparing", request("different", &fixture.cwd()))
            .unwrap_err();
        assert!(error.to_string().contains("different content"), "{error}");
        assert_eq!(collection.send_record("req-preparing"), Some(record));
        assert!(provider.requests().is_empty());
    }

    /// AC: after the queue received a send and the receipt was lost, a
    /// repeated submission while the channel is busy replays the recorded
    /// queue destination without adding a second item or rerouting.
    #[tokio::test]
    async fn orchestration_send_routing_lost_receipt_replays_queue_once() {
        let fixture = Fixture::new();
        let provider = ScriptedProvider::new(vec![]);
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        let chat = engine.service.runtime.chat(ROOT);
        let req = request("received before lost receipt", &fixture.cwd());

        // Rewind hold keeps the kicked driver from starting a model call
        // while the queue still accepts the item.
        chat.queue.lock().unwrap().hold_for_rewind();
        let first = engine
            .service
            .receive_ordinary_send(ROOT, "req-lost-receipt", req.clone())
            .unwrap();
        assert_eq!(first.destination, SendDestination::Queue);
        wait_driver_idle(&chat).await;
        {
            let mut queue = chat.queue.lock().unwrap();
            assert!(queue.has_accepted("req-lost-receipt"));
            assert_eq!(queue.snapshot().pending.len(), 1);
            queue.release_rewind_hold();
        }

        // The channel is busy now; the retry must not choose busy reply.
        chat.driver_running.store(true, Ordering::Release);
        let replay = engine
            .service
            .receive_ordinary_send(ROOT, "req-lost-receipt", req)
            .unwrap();
        assert_eq!(replay, first);
        chat.driver_running.store(false, Ordering::Release);
        {
            let queue = chat.queue.lock().unwrap();
            let snapshot = queue.snapshot();
            assert_eq!(snapshot.pending.len(), 1);
            assert_eq!(snapshot.pending[0].message_id, "req-lost-receipt");
        }
        assert!(
            provider.requests().is_empty(),
            "replaying a receipt runs no model request"
        );
    }

    /// Restart: a route record written before its queue receive is
    /// unconfirmed and left for the user to continue — reopening runs
    /// nothing — and the user's continuation keeps the recorded queue path
    /// even when the channel is busy again.
    #[tokio::test]
    async fn orchestration_send_routing_restart_unconfirmed_waits_for_user() {
        let fixture = Fixture::new();
        let req = request("unconfirmed across restart", &fixture.cwd());
        let fingerprint = request_fingerprint(&req);
        {
            let provider = ScriptedProvider::new(vec![]);
            let engine = fixture.engine(&provider);
            crate::test_rpc::setup_chat(&engine, ROOT).await;
            let collection = engine.service.runtime.task_collection(ROOT).unwrap();
            collection
                .record_send("req-restart", &fingerprint, SendDestination::Queue)
                .unwrap();
        }

        let provider = ScriptedProvider::new(vec![]);
        let engine = fixture.engine(&provider);
        let chat = engine.service.runtime.chat(ROOT);
        {
            let queue = chat.queue.lock().unwrap();
            assert!(!queue.has_accepted("req-restart"));
            assert!(queue.snapshot().pending.is_empty());
        }

        // The channel is busy at continuation time; the persisted queue
        // destination still stands and the user's resend receives it once.
        chat.driver_running.store(true, Ordering::Release);
        let receipt = engine
            .service
            .receive_ordinary_send(ROOT, "req-restart", req)
            .unwrap();
        assert_eq!(
            receipt,
            SendReceipt {
                message_id: "req-restart".into(),
                destination: SendDestination::Queue,
            }
        );
        chat.driver_running.store(false, Ordering::Release);
        {
            let queue = chat.queue.lock().unwrap();
            let snapshot = queue.snapshot();
            assert_eq!(snapshot.pending.len(), 1);
            assert_eq!(snapshot.pending[0].message_id, "req-restart");
            assert!(queue.has_accepted("req-restart"));
        }
        assert!(provider.requests().is_empty());
    }

    /// Restart comparison also recognizes an already persisted user
    /// transcript entry as a received send when the queue no longer holds
    /// the accepted id.
    #[test]
    fn orchestration_send_routing_persisted_user_entry_counts_as_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let queue = Queue::load(dir.path(), ROOT);
        let chat = ChatRuntime::load(dir.path(), ROOT, "test-device");
        assert!(!queue_accepted(&chat, &queue, "req-entry"));

        let entry = SessionMessageEntry {
            id: "req-entry".into(),
            role: MessageRole::User,
            parts: vec![MessagePart::Text {
                id: "t0".into(),
                text: "persisted user message".into(),
            }],
            created_at: 1,
            device_id: "test-device".into(),
            status: None,
            continuation_of: None,
        };
        crate::store::append_transcript_entry(dir.path(), ROOT, &entry).unwrap();
        let reloaded = ChatRuntime::load(dir.path(), ROOT, "test-device");
        assert!(queue_accepted(&reloaded, &queue, "req-entry"));
    }

    /// The route record survives a failed queue receive and fences stay
    /// intact: the retry keeps the recorded queue path (never busy reply)
    /// even when the channel is busy by then.
    #[tokio::test]
    async fn orchestration_send_routing_failed_receive_keeps_record_for_retry() {
        let fixture = Fixture::new();
        let provider = ScriptedProvider::new(vec![]);
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        let chat = engine.service.runtime.chat(ROOT);
        let req = request("blocked by rewind apply", &fixture.cwd());

        chat.queue.lock().unwrap().begin_rewind_apply();
        let error = engine
            .service
            .receive_ordinary_send(ROOT, "req-rewind", req.clone())
            .unwrap_err();
        assert!(error.to_string().contains("rewind must finish"), "{error}");
        let collection = engine.service.runtime.task_collection(ROOT).unwrap();
        let record = collection
            .send_record("req-rewind")
            .expect("route recorded");
        assert_eq!(record.destination, SendDestination::Queue);
        {
            let queue = chat.queue.lock().unwrap();
            assert!(!queue.has_accepted("req-rewind"));
            assert!(queue.snapshot().pending.is_empty());
        }

        // A repeated attempt while the fence is still up stays on the same
        // path and error; it never switches to the busy reply.
        let again = engine
            .service
            .receive_ordinary_send(ROOT, "req-rewind", req.clone())
            .unwrap_err();
        assert!(again.to_string().contains("rewind must finish"), "{again}");
        assert_eq!(collection.send_record("req-rewind"), Some(record.clone()));

        chat.queue.lock().unwrap().finish_rewind_apply();
        chat.driver_running.store(true, Ordering::Release);
        let receipt = engine
            .service
            .receive_ordinary_send(ROOT, "req-rewind", req)
            .unwrap();
        assert_eq!(receipt.destination, SendDestination::Queue);
        chat.driver_running.store(false, Ordering::Release);
        assert_eq!(collection.send_record("req-rewind"), Some(record));
        {
            let queue = chat.queue.lock().unwrap();
            assert!(queue.has_accepted("req-rewind"));
            assert_eq!(queue.snapshot().pending.len(), 1);
        }
    }

    /// Existing storage failures still go through the queue's own error
    /// handling for both the new ordinary entry and the old QueueCommand.
    #[tokio::test]
    async fn orchestration_send_routing_storage_failure_keeps_old_error_path() {
        let fixture = Fixture::new();
        {
            let provider = ScriptedProvider::new(vec![]);
            let engine = fixture.engine(&provider);
            crate::test_rpc::setup_chat(&engine, ROOT).await;
        }
        let queues_dir = fixture.data_dir.path().join("queues");
        std::fs::create_dir_all(&queues_dir).unwrap();
        std::fs::write(queues_dir.join("chat-1.json"), "{").unwrap();

        let provider = ScriptedProvider::new(vec![]);
        let engine = fixture.engine(&provider);
        let chat = engine.service.runtime.chat(ROOT);
        assert!(chat.queue.lock().unwrap().has_storage_failure());
        chat.driver_running.store(true, Ordering::Release);
        let req = request("while queue unreadable", &fixture.cwd());
        let error = engine
            .service
            .receive_ordinary_send(ROOT, "req-corrupt", req.clone())
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Could not read the message queue"),
            "{error}"
        );
        chat.driver_running.store(false, Ordering::Release);
        let collection = engine.service.runtime.task_collection(ROOT).unwrap();
        assert_eq!(
            collection.send_record("req-corrupt").unwrap().destination,
            SendDestination::Queue
        );

        // The old QueueCommand path reports the same existing failure.
        let legacy = engine
            .handle(
                methods::QUEUE_COMMAND,
                json!({
                    "chatId": ROOT,
                    "command": {
                        "kind": "run",
                        "messageId": "legacy-corrupt",
                        "request": req,
                    }
                }),
            )
            .await;
        let error = match legacy {
            Ok(_) => panic!("an unreadable queue must refuse the legacy run"),
            Err(error) => error,
        };
        assert!(
            error
                .to_string()
                .contains("Could not read the message queue"),
            "{error}"
        );
    }

    /// AC: a busy ordinary send does not steer or cancel the running Turn;
    /// explicit queueing and explicit Steer through the old QueueCommand
    /// keep their rules.
    #[tokio::test]
    async fn orchestration_send_routing_busy_does_not_steer_and_old_paths_keep_rules() {
        let fixture = Fixture::new();
        let gate = Arc::new(Notify::new());
        let provider = ScriptedProvider::new(vec![
            ScriptedReply::gated(gate.clone(), "answer A"),
            ScriptedReply::text("answer after steer"),
        ]);
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        crate::test_rpc::run_prompt(&engine, ROOT, &fixture.cwd(), "A").await;
        wait_for_requests(&provider, 1).await;
        let chat = engine.service.runtime.chat(ROOT);
        let cancel = chat
            .cancel
            .lock()
            .unwrap()
            .clone()
            .expect("running turn token");

        let receipt = engine
            .service
            .receive_ordinary_send(
                ROOT,
                "req-busy",
                request("question while running", &fixture.cwd()),
            )
            .unwrap();
        assert_eq!(receipt.destination, SendDestination::BusyReply);
        assert!(
            !cancel.is_cancelled(),
            "a busy ordinary send must not steer or cancel the running turn"
        );
        {
            let queue = chat.queue.lock().unwrap();
            assert!(queue.snapshot().pending.is_empty());
            assert!(queue.has_started_turn());
        }
        assert_eq!(provider.requests().len(), 1);

        // Old explicit queue still queues behind the live turn.
        crate::test_rpc::run_prompt(&engine, ROOT, &fixture.cwd(), "explicit queued").await;
        {
            let queue = chat.queue.lock().unwrap();
            let snapshot = queue.snapshot();
            assert_eq!(snapshot.pending.len(), 1);
            assert_eq!(snapshot.pending[0].request.prompt, "explicit queued");
        }
        assert_eq!(provider.requests().len(), 1);

        // Old explicit Steer still interrupts and promotes its message.
        let steer = request("steered prompt", &fixture.cwd());
        engine
            .handle(
                methods::QUEUE_COMMAND,
                json!({
                    "chatId": ROOT,
                    "command": {
                        "kind": "steer",
                        "prompt": "steered prompt",
                        "messageId": "steer-1",
                        "request": steer,
                    }
                }),
            )
            .await
            .unwrap();
        assert!(cancel.is_cancelled());
        {
            let queue = chat.queue.lock().unwrap();
            let snapshot = queue.snapshot();
            assert_eq!(snapshot.pending.len(), 2);
            assert!(
                snapshot
                    .pending
                    .iter()
                    .any(|item| item.message_id == "steer-1")
            );
        }
        assert_eq!(provider.requests().len(), 1);
    }

    /// AC: a paused queue's manual send keeps the attended-send rule on the
    /// old QueueCommand path.
    #[tokio::test]
    async fn orchestration_send_routing_paused_old_manual_send_keeps_attended_grant() {
        let fixture = Fixture::new();
        let provider = ScriptedProvider::new(vec![]);
        let engine = fixture.engine(&provider);
        crate::test_rpc::setup_chat(&engine, ROOT).await;
        let chat = engine.service.runtime.chat(ROOT);
        {
            let mut queue = chat.queue.lock().unwrap();
            queue.pause(true).unwrap();
            // Keeps the admitted attended turn from launching a model call;
            // the grant and unpause are already committed.
            queue.hold_for_rewind();
        }
        let req = request("manual send through pause", &fixture.cwd());
        engine
            .handle(
                methods::QUEUE_COMMAND,
                json!({
                    "chatId": ROOT,
                    "command": {
                        "kind": "run",
                        "messageId": "paused-manual",
                        "request": req,
                    }
                }),
            )
            .await
            .unwrap();
        {
            let queue = chat.queue.lock().unwrap();
            let snapshot = queue.snapshot();
            assert_eq!(snapshot.pending.len(), 1);
            assert_eq!(snapshot.pending[0].message_id, "paused-manual");
            assert!(
                !snapshot.paused,
                "the attended send grants one run and lifts the pause"
            );
        }
        assert!(provider.requests().is_empty());
    }
}
