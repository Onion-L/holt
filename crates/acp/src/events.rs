//! The `session/update` stream, forwarded verbatim from the agent.
//! Normalizing these into Holt transcript parts is the engine executor's
//! job (task 12); this crate only guarantees ordering per connection and
//! that update kinds the executor does not interpret are forwarded for
//! it to classify, instead of failing the decode here.

use crate::schema::{SessionId, SessionNotification, SessionUpdate};

/// One agent notification: which native session it belongs to and the
/// update payload.
#[derive(Debug, Clone)]
pub struct AcpEvent {
    pub session_id: SessionId,
    pub update: SessionUpdate,
}

impl From<SessionNotification> for AcpEvent {
    fn from(notification: SessionNotification) -> Self {
        Self {
            session_id: notification.session_id,
            update: notification.update,
        }
    }
}

impl AcpEvent {
    /// The native tool-call id when this update is tool-shaped
    /// (`tool_call` / `tool_call_update`), either flavour of id the schema
    /// carries. `None` for prose/config/usage updates.
    pub fn tool_call_id(&self) -> Option<&str> {
        match &self.update {
            SessionUpdate::ToolCall(call) => Some(call.tool_call_id.0.as_ref()),
            SessionUpdate::ToolCallUpdate(call) => Some(call.tool_call_id.0.as_ref()),
            _ => None,
        }
    }
}
