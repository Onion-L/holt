//! The chat usage feed: the `WatchChatUsage` subscription that lands each
//! `ChatUsage` frame on the selected chat, and the shared next-request
//! preview behind the usage popover and the right-pane report.
//!
//! Two rules tie them together. A frame that lands a snapshot frees the
//! pending preview marker, so the next open may ask again; and a preview
//! reply only fills a chat that still has no snapshot — it never replaces
//! one the watch delivered first. `AppState` owns the watch task and clears
//! the marker on attach and chat switch.

use super::*;

pub(crate) fn spawn_watch(
    cx: &mut Context<AppState>,
    handle: EngineHandle,
    chat_id: String,
) -> Task<()> {
    cx.spawn(async move |this, cx| {
        loop {
            let result = handle
                .client()
                .subscribe_checked(
                    methods::WATCH_CHAT_USAGE,
                    serde_json::json!({"chatId": chat_id}),
                )
                .await;
            let unsupported = matches!(&result, Err(RpcError::UnknownMethod(_)));
            if let Ok(mut rx) = result {
                while let Some(value) = rx.recv().await {
                    let Ok(usage) = WatchCoordinator::decode::<ChatUsage>(value) else {
                        break;
                    };
                    if this
                        .update(cx, |state, cx| {
                            if state.selected_chat.as_deref() == Some(&chat_id) {
                                // A landed snapshot answers the pending
                                // preview request — the slot frees for the
                                // next one.
                                let snapshot_landed = usage.context.is_some();
                                state.chat_usage = Some(usage);
                                if snapshot_landed {
                                    state.context_preview_pending = None;
                                }
                                cx.notify();
                            }
                        })
                        .is_err()
                    {
                        return;
                    }
                }
            }
            if this
                .update(cx, |state, cx| {
                    if state.selected_chat.as_deref() == Some(&chat_id) {
                        state.chat_usage = None;
                        cx.notify();
                    }
                })
                .is_err()
                || unsupported
            {
                return;
            }
            cx.background_executor()
                .timer(WatchCoordinator::RETRY_DELAY)
                .await;
        }
    })
}

/// Ask the engine for the report's next-request Context preview — the shared
/// request path for the usage popover and the right-pane report tab.
///
/// One request per chat at a time: the pending marker keeps the two surfaces
/// from racing each other into duplicate preview builds (each one mounts
/// MCP). The unary reply doubles as the watch's fallback — if the frame
/// stream dropped the snapshot, it lands here instead, so the report never
/// parks on its preparing state; a failed reply frees the marker so the next
/// open retries.
pub(crate) async fn request_context_preview(
    state: gpui::WeakEntity<AppState>,
    cx: &mut gpui::AsyncApp,
) {
    let request = state
        .update(cx, |state, _| {
            let chat_id = state.selected_chat.clone()?;
            let engine = state.engine().cloned()?;
            let needed = state
                .chat_usage
                .as_ref()
                .and_then(|usage| usage.context.as_ref())
                .is_none()
                && state.context_preview_pending.as_deref() != Some(chat_id.as_str());
            needed.then(|| {
                state.context_preview_pending = Some(chat_id.clone());
                (chat_id, engine)
            })
        })
        .ok()
        .flatten();
    let Some((chat_id, engine)) = request else {
        return;
    };
    let reply = engine
        .client()
        .call(
            methods::PREVIEW_CHAT_CONTEXT,
            serde_json::json!({"chatId": chat_id}),
        )
        .await;
    match reply {
        Ok(value) => {
            let snapshot: Option<holt_proto::ChatContextSnapshot> =
                serde_json::from_value(value).ok();
            let _ = state.update(cx, |state, cx| {
                if state.selected_chat.as_deref() != Some(chat_id.as_str()) {
                    return;
                }
                state.context_preview_pending = None;
                // The watch normally lands the frame first; grafting only
                // matters when it dropped this snapshot — otherwise this is
                // a no-op.
                if let Some(snapshot) = snapshot
                    && state
                        .chat_usage
                        .as_ref()
                        .and_then(|usage| usage.context.as_ref())
                        .is_none()
                    && let Some(usage) = state.chat_usage.as_mut()
                {
                    usage.context = Some(Arc::new(snapshot));
                    cx.notify();
                }
            });
        }
        Err(error) => {
            tracing::warn!(%error, "context preview failed");
            // A failed preview frees the slot so the next open retries
            // instead of parking on the pending marker forever.
            let _ = state.update(cx, |state, _| {
                if state.context_preview_pending.as_deref() == Some(chat_id.as_str()) {
                    state.context_preview_pending = None;
                }
            });
        }
    }
}

#[cfg(test)]
mod tests;
