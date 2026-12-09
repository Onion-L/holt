//! Capability and session-config projections over ACP responses: what an
//! agent declared at `initialize`, and the current values of its dynamic
//! session config options (model, thinking, …). Interpretation of those
//! values (which option is the model, which choices are thinking levels)
//! belongs to the engine's catalog; this module only reads the wire
//! shape faithfully.

use agent_client_protocol::schema::ProtocolVersion;

use crate::schema::{
    AgentCapabilities, AuthMethod, Implementation, InitializeResponse, SessionConfigKind,
    SessionConfigOption,
};

/// The distilled `initialize` answer: protocol version, agent identity,
/// declared capabilities, and auth methods, kept raw enough for the
/// engine's compatibility probe to make its own admission decision.
#[derive(Debug, Clone)]
pub struct AgentIdentity {
    pub protocol_version: ProtocolVersion,
    pub info: Option<Implementation>,
    pub capabilities: AgentCapabilities,
    pub auth_methods: Vec<AuthMethod>,
    /// The response `_meta`, verbatim.
    pub meta: Option<crate::schema::Meta>,
}

impl From<&InitializeResponse> for AgentIdentity {
    fn from(response: &InitializeResponse) -> Self {
        Self {
            protocol_version: response.protocol_version,
            info: response.agent_info.clone(),
            capabilities: response.agent_capabilities.clone(),
            auth_methods: response.auth_methods.clone(),
            meta: response.meta.clone(),
        }
    }
}

impl AgentIdentity {
    /// Whether the agent declared `session/load`.
    pub fn supports_load_session(&self) -> bool {
        self.capabilities.load_session
    }

    /// Whether the agent declared HTTP MCP. The standard capability is
    /// authoritative; an Antigravity `_meta` declaration counts only when
    /// this crate's caller has probed the runtime (tech-design §3.7).
    pub fn supports_http_mcp(&self) -> bool {
        self.capabilities.mcp_capabilities.http
    }

    /// Whether the agent can accept image prompt content.
    pub fn supports_image_input(&self) -> bool {
        self.capabilities.prompt_capabilities.image
    }
}

/// One dynamic session config option (model selector, thinking selector,
/// …) as the agent currently offers it.
pub type SessionConfigOptionView<'a> = &'a SessionConfigOption;

/// Finds a config option by id in a response's option list.
pub fn find_option<'a>(
    options: &'a [SessionConfigOption],
    config_id: &str,
) -> Option<&'a SessionConfigOption> {
    options
        .iter()
        .find(|option| option.id.0.as_ref() == config_id)
}

/// The current selected value id of a `select`-style config option, or
/// `"true"`/`"false"` for a boolean toggle.
pub fn current_value_id(option: &SessionConfigOption) -> Option<String> {
    match &option.kind {
        SessionConfigKind::Select(select) => Some(select.current_value.0.to_string()),
        SessionConfigKind::Boolean(boolean) => Some(boolean.current_value.to_string()),
        _ => None,
    }
}
