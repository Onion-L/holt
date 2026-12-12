//! Client side: request/stream multiplexing over string frames.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::{mpsc, oneshot};

use crate::{ClientFrame, RpcError, RpcErrorCode, ServerFrame};

/// Per-stream queue depth. Bounded: route_frame awaits a full queue, pausing
/// the connection reader — transport backpressure instead of unbounded growth
/// when a consumer stalls behind a fast producer (watch frames every 120ms
/// during streaming used to pile up whole-transcript payloads here).
const STREAM_QUEUE_CAP: usize = 256;

enum Pending {
    Call(oneshot::Sender<Result<serde_json::Value, RpcError>>),
    /// A stream's item queue. `ready` carries `subscribe_checked`'s
    /// handshake until the server acknowledges — `None` for a plain stream,
    /// and for a checked one once its items are under way.
    Stream {
        items: mpsc::Sender<serde_json::Value>,
        end: oneshot::Sender<Result<(), RpcError>>,
        ready: Option<oneshot::Sender<Result<(), RpcError>>>,
    },
}

struct Shared {
    pending: Mutex<HashMap<u64, Pending>>,
    /// Cancellation frames on their way to the outbound queue. Unbounded,
    /// and drained by a task on the client's runtime: a subscription can be
    /// dropped from any thread, outside a runtime included, and with the
    /// outbound queue full — neither may lose its cancel.
    cancels: mpsc::UnboundedSender<String>,
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Pending>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A multiplexing RPC client over a string-frame duplex ([`crate::memory_client`]).
/// Cheap to clone-by-Arc internally; use one per connection.
pub struct RpcClient {
    out: mpsc::Sender<String>,
    shared: Arc<Shared>,
    next_id: AtomicU64,
    reader: tokio::task::JoinHandle<()>,
    /// Drains [`Shared::cancels`] into `out`. Aborted with the reader when
    /// the client goes, so it does not hold the outbound queue open.
    cancel_pump: tokio::task::JoinHandle<()>,
}

/// A stream receiver whose drop immediately cancels the server-side task —
/// every [`RpcClient::subscribe`] and [`RpcClient::subscribe_checked`]
/// stream arrives as one, so a stream never outlives the code reading it.
pub struct RpcSubscription {
    id: u64,
    items: mpsc::Receiver<serde_json::Value>,
    end: Option<oneshot::Receiver<Result<(), RpcError>>>,
    shared: Arc<Shared>,
}

impl RpcSubscription {
    pub async fn recv(&mut self) -> Option<serde_json::Value> {
        self.items.recv().await
    }

    pub async fn recv_result(&mut self) -> Result<Option<serde_json::Value>, RpcError> {
        if let Some(item) = self.items.recv().await {
            return Ok(Some(item));
        }
        if let Some(end) = self.end.take() {
            end.await.map_err(|_| RpcError::Closed)??;
        }
        Ok(None)
    }
}

impl Drop for RpcSubscription {
    fn drop(&mut self) {
        if self.shared.lock().remove(&self.id).is_none() {
            return;
        }
        let Ok(frame) = serde_json::to_string(&ClientFrame {
            id: self.id,
            method: None,
            params: serde_json::Value::Null,
            cancel: true,
        }) else {
            return;
        };
        // Handed to the pump rather than pushed straight at the outbound
        // queue: that queue is bounded, and a drop must never wait for room
        // — nor depend on a runtime handle being ambient where it runs.
        // A closed pump means the client is gone and its connection with it.
        let _ = self.shared.cancels.send(frame);
    }
}

impl RpcClient {
    /// Wrap an existing duplex: `out` carries client frames, `inbound` server frames.
    pub fn new(out: mpsc::Sender<String>, mut inbound: mpsc::Receiver<String>) -> Self {
        let (cancels, mut cancel_queue) = mpsc::unbounded_channel::<String>();
        let shared = Arc::new(Shared {
            pending: Mutex::new(HashMap::new()),
            cancels,
        });
        let pump_out = out.clone();
        let cancel_pump = tokio::spawn(async move {
            while let Some(frame) = cancel_queue.recv().await {
                if pump_out.send(frame).await.is_err() {
                    break; // the connection is gone
                }
            }
        });
        let reader_shared = shared.clone();
        let reader_out = out.clone();
        let reader = tokio::spawn(async move {
            while let Some(payload) = inbound.recv().await {
                for line in payload.lines() {
                    let line = line.trim();
                    if line.is_empty() {
                        continue;
                    }
                    let frame: ServerFrame = match serde_json::from_str(line) {
                        Ok(frame) => frame,
                        Err(err) => {
                            tracing::warn!(error = %err, "rpc: dropping malformed server frame");
                            continue;
                        }
                    };
                    route_frame(&reader_shared, &reader_out, frame).await;
                }
            }
            // Connection closed: fail everything still pending.
            let drained: Vec<Pending> = {
                let mut pending = reader_shared.lock();
                pending.drain().map(|(_, p)| p).collect()
            };
            for entry in drained {
                match entry {
                    Pending::Call(tx) => {
                        let _ = tx.send(Err(RpcError::Closed));
                    }
                    Pending::Stream {
                        ready: Some(ready), ..
                    } => {
                        let _ = ready.send(Err(RpcError::Closed));
                    }
                    Pending::Stream { ready: None, .. } => {}
                }
                // Stream item receivers end by sender drop.
            }
        });
        Self {
            out,
            shared,
            next_id: AtomicU64::new(1),
            reader,
            cancel_pump,
        }
    }

    /// Unary request.
    pub async fn call(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, RpcError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.shared.lock().insert(id, Pending::Call(tx));
        self.send(ClientFrame {
            id,
            method: Some(method.into()),
            params,
            cancel: false,
        })
        .await
        .inspect_err(|_| {
            self.shared.lock().remove(&id);
        })?;
        rx.await.map_err(|_| RpcError::Closed)?
    }

    /// Typed unary request.
    pub async fn call_as<T: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<T, RpcError> {
        let value = self.call(method, params).await?;
        serde_json::from_value(value).map_err(|e| RpcError::BadParams(e.to_string()))
    }

    /// Streaming request: items arrive on the receiver; it closes when the server sends
    /// `{done}` or `{err}`, or the connection drops. Dropping the receiver cancels the
    /// stream server-side AT ONCE — it sends `{id, cancel}` from its own drop. Waiting
    /// for the connection reader to notice a dead channel would only cancel at the
    /// stream's next item, so an idle stream kept whatever the service held to serve
    /// it (a filesystem watcher, a per-chat watch task) alive past its last reader.
    pub async fn subscribe(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<RpcSubscription, RpcError> {
        self.open_stream(method, params, None).await
    }

    /// Streaming request with a server acknowledgement before returning.
    ///
    /// Use this for optional/versioned stream methods: an older server's
    /// `unknown method` is returned distinctly instead of looking like an empty stream.
    pub async fn subscribe_checked(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<RpcSubscription, RpcError> {
        let (ready_tx, ready_rx) = oneshot::channel();
        let subscription = self.open_stream(method, params, Some(ready_tx)).await?;
        ready_rx.await.map_err(|_| RpcError::Closed)??;
        Ok(subscription)
    }

    /// Register a stream request and send its frame. `ready` is the
    /// readiness handshake's sender, when the caller wants one.
    async fn open_stream(
        &self,
        method: &str,
        params: serde_json::Value,
        ready: Option<oneshot::Sender<Result<(), RpcError>>>,
    ) -> Result<RpcSubscription, RpcError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (items_tx, items_rx) = mpsc::channel(STREAM_QUEUE_CAP);
        let (end, result) = oneshot::channel();
        self.shared.lock().insert(
            id,
            Pending::Stream {
                items: items_tx,
                end,
                ready,
            },
        );
        self.send(ClientFrame {
            id,
            method: Some(method.into()),
            params,
            cancel: false,
        })
        .await
        .inspect_err(|_| {
            self.shared.lock().remove(&id);
        })?;
        Ok(RpcSubscription {
            id,
            items: items_rx,
            end: Some(result),
            shared: self.shared.clone(),
        })
    }

    async fn send(&self, frame: ClientFrame) -> Result<(), RpcError> {
        let json = serde_json::to_string(&frame)
            .map_err(|e| RpcError::Transport(format!("serialize frame: {e}")))?;
        self.out.send(json).await.map_err(|_| RpcError::Closed)
    }
}

impl Drop for RpcClient {
    fn drop(&mut self) {
        self.reader.abort();
        self.cancel_pump.abort();
        self.shared.lock().clear();
    }
}

async fn route_frame(shared: &Arc<Shared>, out: &mpsc::Sender<String>, frame: ServerFrame) {
    let id = frame.id;
    if let Some(err) = frame.err {
        let error = wire_error(err, frame.err_code);
        match shared.lock().remove(&id) {
            Some(Pending::Call(tx)) => {
                let _ = tx.send(Err(error));
            }
            Some(Pending::Stream {
                ready: Some(ready), ..
            }) => {
                let _ = ready.send(Err(error));
            }
            Some(Pending::Stream {
                end, ready: None, ..
            }) => {
                let _ = end.send(Err(error));
            }
            None => {}
        }
        return;
    }
    if let Some(value) = frame.ok {
        let mut pending = shared.lock();
        if matches!(pending.get(&id), Some(Pending::Call(_))) {
            if let Some(Pending::Call(tx)) = pending.remove(&id) {
                let _ = tx.send(Ok(value));
            }
        } else if let Some(Pending::Stream { ready, .. }) = pending.get_mut(&id)
            && let Some(ready) = ready.take()
        {
            let _ = ready.send(Ok(()));
        }
        return;
    }
    if let Some(item) = frame.item {
        let ready = match shared.lock().get_mut(&id) {
            Some(Pending::Stream { ready, .. }) => ready.take(),
            _ => None,
        };
        if let Some(ready) = ready {
            let _ = ready.send(Ok(()));
        }
        // Clone the sender out of the lock: the bounded send must await
        // (backpressure) without holding `shared`.
        let tx = match shared.lock().get(&id) {
            Some(Pending::Stream { items, .. }) => Some(items.clone()),
            _ => None,
        };
        let dead = match tx {
            Some(tx) => tx.send(item).await.is_err(),
            None => false,
        };
        if dead {
            // Receiver was dropped — cancel server-side and forget the stream.
            shared.lock().remove(&id);
            if let Ok(json) = serde_json::to_string(&ClientFrame {
                id,
                method: None,
                params: serde_json::Value::Null,
                cancel: true,
            }) {
                let _ = out.send(json).await;
            }
        }
        return;
    }
    if frame.done
        && let Some(Pending::Stream { ready, end, .. }) = shared.lock().remove(&id)
    {
        if let Some(ready) = ready {
            let _ = ready.send(Ok(()));
        }
        let _ = end.send(Ok(()));
    }
}

/// Decode a wire error: the code field classifies exactly; the Display
/// prefix fallback decodes frames from a peer that predates codes.
pub(crate) fn wire_error(error: String, code: Option<String>) -> RpcError {
    match code.as_deref().map(RpcErrorCode::parse) {
        Some(Some(RpcErrorCode::UnknownMethod)) => RpcError::UnknownMethod(
            error
                .strip_prefix("unknown method: ")
                .unwrap_or(&error)
                .to_owned(),
        ),
        Some(Some(code)) => RpcError::Coded {
            code,
            message: error,
        },
        // A code this build doesn't know: the text is all the server
        // vouches for. The legacy prefix speaks only for peers that
        // predate the code field, so it never applies here.
        Some(None) => RpcError::Failed(error),
        None => error
            .strip_prefix("unknown method: ")
            .map(|method| RpcError::UnknownMethod(method.to_owned()))
            .unwrap_or(RpcError::Failed(error)),
    }
}
