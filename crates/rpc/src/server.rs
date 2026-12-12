//! Server side: dispatch loop over string frames.

use std::collections::HashMap;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use futures::StreamExt;
use tokio::sync::mpsc;

use crate::{ClientFrame, RpcError, RpcErrorCode, RpcReply, RpcService, ServerFrame};

tokio::task_local! {
    static CANCELLED: Arc<AtomicBool>;
}

pub fn request_cancelled() -> bool {
    CANCELLED
        .try_with(|flag| flag.load(Ordering::Acquire))
        .unwrap_or(false)
}

struct Running {
    task: tokio::task::AbortHandle,
    cancelled: Arc<AtomicBool>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        self.task.abort();
    }
}

/// Serve one connection: read client frames from `inbound`, write server frames to `out`.
/// Returns when `inbound` closes; all in-flight request tasks are aborted on exit.
pub async fn serve_connection(
    service: Arc<dyn RpcService>,
    out: mpsc::Sender<String>,
    mut inbound: mpsc::Receiver<String>,
) {
    let mut running: HashMap<u64, Running> = HashMap::new();
    while let Some(payload) = tokio::select! {
        payload = inbound.recv() => payload,
        _ = out.closed() => None,
    } {
        // ndjson: a transport may batch several frames per message.
        for line in payload.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let frame: ClientFrame = match serde_json::from_str(line) {
                Ok(frame) => frame,
                Err(err) => {
                    tracing::warn!(error = %err, "rpc: dropping malformed client frame");
                    continue;
                }
            };
            running.retain(|_, request| !request.task.is_finished());
            if frame.cancel {
                running.remove(&frame.id);
                continue;
            }
            let Some(method) = frame.method else {
                tracing::warn!(id = frame.id, "rpc: frame has neither method nor cancel");
                continue;
            };
            let cancelled = Arc::new(AtomicBool::new(false));
            let task = tokio::spawn(CANCELLED.scope(
                cancelled.clone(),
                handle_request(service.clone(), out.clone(), frame.id, method, frame.params),
            ));
            running.insert(
                frame.id,
                Running {
                    task: task.abort_handle(),
                    cancelled,
                },
            );
        }
    }
}

async fn handle_request(
    service: Arc<dyn RpcService>,
    out: mpsc::Sender<String>,
    id: u64,
    method: String,
    params: serde_json::Value,
) {
    let send = |frame: ServerFrame| {
        let out = out.clone();
        async move {
            match serde_json::to_string(&frame) {
                Ok(json) => out.send(json).await.map_err(|_| RpcError::Closed),
                Err(err) => {
                    tracing::error!(error = %err, "rpc: failed to serialize server frame");
                    Err(RpcError::Closed)
                }
            }
        }
    };
    match service.handle(&method, params).await {
        Ok(RpcReply::Value(value)) => {
            let _ = send(ServerFrame {
                id,
                ok: Some(value),
                ..Default::default()
            })
            .await;
        }
        Ok(RpcReply::Stream(mut stream)) => {
            // Only the versioned checkout-PR stream uses an explicit readiness
            // frame. Sending it for legacy streams would make older clients remove
            // their pending stream as if it were a unary response.
            if method == crate::methods::WATCH_CHECKOUT_CHANGE_REQUEST
                && send(ServerFrame {
                    id,
                    ok: Some(serde_json::json!({ "stream": true })),
                    ..Default::default()
                })
                .await
                .is_err()
            {
                return;
            }
            while let Some(item) = stream.next().await {
                if send(ServerFrame {
                    id,
                    item: Some(item),
                    ..Default::default()
                })
                .await
                .is_err()
                {
                    return; // connection gone
                }
            }
            let _ = send(ServerFrame {
                id,
                done: true,
                ..Default::default()
            })
            .await;
        }
        Err(err) => {
            let mut frame = ServerFrame {
                id,
                err: Some(err.to_string()),
                ..Default::default()
            };
            frame.err_code = err.code().map(RpcErrorCode::wire_name).map(str::to_owned);
            let _ = send(frame).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::Mutex, time::Duration};
    use tokio::sync::oneshot;

    struct WaitingService {
        started: Mutex<Option<oneshot::Sender<()>>>,
        resume: Mutex<std::sync::mpsc::Receiver<()>>,
        observed: Mutex<Option<oneshot::Sender<bool>>>,
    }

    #[async_trait::async_trait]
    impl RpcService for WaitingService {
        async fn handle(&self, _: &str, _: serde_json::Value) -> Result<RpcReply, RpcError> {
            self.started
                .lock()
                .unwrap()
                .take()
                .unwrap()
                .send(())
                .unwrap();
            self.resume
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            self.observed
                .lock()
                .unwrap()
                .take()
                .unwrap()
                .send(request_cancelled())
                .unwrap();
            RpcReply::value(&())
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancellation_is_visible_before_a_synchronous_commit_even_without_an_await() {
        let (started, waiting) = oneshot::channel();
        let (resume, pause) = std::sync::mpsc::channel();
        let (observed, result) = oneshot::channel();
        let service = Arc::new(WaitingService {
            started: Mutex::new(Some(started)),
            resume: Mutex::new(pause),
            observed: Mutex::new(Some(observed)),
        });
        let (input, inbound) = mpsc::channel(2);
        let (out, _reader) = mpsc::channel(2);
        let server = tokio::spawn(serve_connection(service, out, inbound));
        input
            .send(r#"{"id":1,"method":"Wait"}"#.into())
            .await
            .unwrap();
        waiting.await.unwrap();
        input
            .send(r#"{"id":1,"cancel":true}"#.into())
            .await
            .unwrap();
        drop(input);
        server.await.unwrap();
        resume.send(()).unwrap();
        assert!(result.await.unwrap());
    }
}
