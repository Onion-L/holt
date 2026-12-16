//! Shared policy for engine watch tasks.
//!
//! The gpui task owns the final state update, but subscription policy and frame
//! decoding live behind this small seam so every watch has the same behavior.

use std::time::Duration;

use serde::de::DeserializeOwned;

use holt_rpc::RpcError;

pub(crate) struct WatchCoordinator;

impl WatchCoordinator {
    pub(crate) const RETRY_DELAY: Duration = Duration::from_secs(2);

    pub(crate) fn decode<T: DeserializeOwned>(
        value: serde_json::Value,
    ) -> Result<T, serde_json::Error> {
        serde_json::from_value(value)
    }

    /// What a failed watch subscription means for its surface: an engine
    /// that does not serve the method at all is a permanent posture for
    /// this attachment, everything else (storage, transport, refusal) is a
    /// real failure to retry around — never a silent downgrade to empty.
    pub(crate) fn classify_subscribe_error(error: &RpcError) -> WatchSupport {
        match error {
            RpcError::UnknownMethod(_) => WatchSupport::Unsupported,
            _ => WatchSupport::Retry,
        }
    }
}

/// How a surface reacts to its watch subscription failing (see
/// [`WatchCoordinator::classify_subscribe_error`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WatchSupport {
    /// The engine doesn't serve the method: hide the surface's new entries
    /// and stop asking.
    Unsupported,
    /// A real failure: keep the surface's error state and retry later.
    Retry,
}

#[cfg(test)]
mod tests {
    use super::{WatchCoordinator, WatchSupport};
    use holt_rpc::RpcError;

    #[test]
    fn malformed_frames_fail_at_the_coordinator_seam() {
        let result = WatchCoordinator::decode::<Vec<String>>(serde_json::json!({"bad": true}));
        assert!(result.is_err());
    }

    /// An old backend is a permanent posture, everything else retries —
    /// including coded failures, which must never read as unsupported.
    #[test]
    fn watch_coordinator_classifies_unknown_method_and_real_failures_apart() {
        assert_eq!(
            WatchCoordinator::classify_subscribe_error(&RpcError::UnknownMethod(
                "WatchChatTasks".into()
            )),
            WatchSupport::Unsupported
        );
        for failure in [
            RpcError::Failed("storage is broken".into()),
            RpcError::Transport("connection dropped".into()),
            RpcError::Closed,
            RpcError::Coded {
                code: holt_rpc::RpcErrorCode::StaleTask,
                message: "stale".into(),
            },
        ] {
            assert_eq!(
                WatchCoordinator::classify_subscribe_error(&failure),
                WatchSupport::Retry,
                "{failure} is a real failure, not an unsupported method"
            );
        }
    }
}
