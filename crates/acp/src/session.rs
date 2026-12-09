//! Session lifecycle requests over an [`AcpConnection`]: new / load /
//! resume / close, prompt, cancel, and dynamic config options. The
//! engine's session manager (task 11) owns *when* each is sent — binding
//! identity, handoff, idempotency keys; this module only builds and
//! awaits the wire requests.

use std::path::PathBuf;

use crate::connection::AcpConnection;
use crate::schema::{
    CancelNotification, CloseSessionRequest, ContentBlock, LoadSessionRequest, McpServer, Meta,
    NewSessionRequest, NewSessionResponse, PromptRequest, PromptResponse, ResumeSessionRequest,
    ResumeSessionResponse, SessionConfigId, SessionConfigOptionValue, SessionConfigValueId,
    SessionId, SetSessionConfigOptionRequest, SetSessionConfigOptionResponse, TextContent,
};

/// Everything the engine passes when opening (or reopening) a native
/// session: where it runs, which MCP servers it may reach, and any
/// `_meta` extensions (the Antigravity system-prompt append rides here).
#[derive(Debug, Clone, Default)]
pub struct SessionConfig {
    pub cwd: PathBuf,
    pub mcp_servers: Vec<McpServer>,
    pub meta: Option<Meta>,
    /// The standard ACP system-prompt channel, only when the agent
    /// advertised `sessionCapabilities.systemPrompt`.
    pub system_prompt: Option<String>,
}

/// The value the engine asks a `select`-style config option to take.
pub fn config_value_id(value: impl Into<String>) -> SessionConfigOptionValue {
    SessionConfigOptionValue::ValueId {
        value: SessionConfigValueId::from(value.into()),
    }
}

impl AcpConnection {
    /// `session/new`. Async because the response carries the session's
    /// dynamic config options (models) the caller must read before the
    /// first prompt.
    pub async fn session_new(&self, config: SessionConfig) -> crate::AcpResult<NewSessionResponse> {
        let mut request = NewSessionRequest::new(config.cwd).mcp_servers(config.mcp_servers);
        if let Some(prompt) = config.system_prompt {
            request =
                request.system_prompt(crate::schema::SystemPrompt::new(vec![ContentBlock::Text(
                    TextContent::new(prompt),
                )]));
        }
        if let Some(meta) = config.meta {
            request = request.meta(meta);
        }
        self.cx()
            .send_request(request)
            .block_task()
            .await
            .map_err(crate::AcpError::from)
    }

    /// `session/load`: replay-only restore. The agent re-sends history as
    /// `session/update` notifications; callers must treat those as
    /// records to reconcile, never as work to re-execute (task 11).
    pub async fn session_load(
        &self,
        session_id: &SessionId,
        config: SessionConfig,
    ) -> crate::AcpResult<crate::schema::LoadSessionResponse> {
        let mut request =
            LoadSessionRequest::new(session_id.clone(), config.cwd).mcp_servers(config.mcp_servers);
        if let Some(prompt) = config.system_prompt {
            request =
                request.system_prompt(crate::schema::SystemPrompt::new(vec![ContentBlock::Text(
                    TextContent::new(prompt),
                )]));
        }
        if let Some(meta) = config.meta {
            request = request.meta(meta);
        }
        self.cx()
            .send_request(request)
            .block_task()
            .await
            .map_err(crate::AcpError::from)
    }

    /// `session/resume`: reattach to a stored native session without
    /// replaying its history.
    pub async fn session_resume(
        &self,
        session_id: &SessionId,
        config: SessionConfig,
    ) -> crate::AcpResult<ResumeSessionResponse> {
        let mut request = ResumeSessionRequest::new(session_id.clone(), config.cwd)
            .mcp_servers(config.mcp_servers);
        if let Some(prompt) = config.system_prompt {
            request =
                request.system_prompt(crate::schema::SystemPrompt::new(vec![ContentBlock::Text(
                    TextContent::new(prompt),
                )]));
        }
        if let Some(meta) = config.meta {
            request = request.meta(meta);
        }
        self.cx()
            .send_request(request)
            .block_task()
            .await
            .map_err(crate::AcpError::from)
    }

    /// `session/close`, when the agent declared it. Fire-and-forget from
    /// the caller's perspective: a refusal here must not block a switch,
    /// so errors surface as `Err` for the caller to log, not act on.
    pub async fn session_close(&self, session_id: &SessionId) -> crate::AcpResult<()> {
        self.cx()
            .send_request(CloseSessionRequest::new(session_id.clone()))
            .block_task()
            .await
            .map_err(crate::AcpError::from)?;
        Ok(())
    }

    /// `session/prompt` with plain text content. Events for the prompt
    /// arrive on [`AcpConnection::next_event`] until this resolves.
    pub async fn prompt_text(
        &self,
        session_id: &SessionId,
        text: impl Into<String>,
    ) -> crate::AcpResult<PromptResponse> {
        self.prompt_blocks(session_id, vec![ContentBlock::Text(TextContent::new(text))])
            .await
    }

    /// `session/prompt` with caller-built content blocks (text, images).
    pub async fn prompt_blocks(
        &self,
        session_id: &SessionId,
        blocks: Vec<ContentBlock>,
    ) -> crate::AcpResult<PromptResponse> {
        self.cx()
            .send_request(PromptRequest::new(session_id.clone(), blocks))
            .block_task()
            .await
            .map_err(crate::AcpError::from)
    }

    /// `session/cancel` notification. The prompt request still resolves
    /// (with a cancelled stop reason); this never blocks the caller.
    pub fn cancel(&self, session_id: &SessionId) -> crate::AcpResult<()> {
        self.cx()
            .send_notification(CancelNotification::new(session_id.clone()))
            .map_err(crate::AcpError::from)
    }

    /// `session/set_config_option` — how a model/thinking change lands on
    /// a live session without recreating it (REQ-05).
    pub async fn set_config_option(
        &self,
        session_id: &SessionId,
        config_id: &str,
        value: SessionConfigOptionValue,
    ) -> crate::AcpResult<SetSessionConfigOptionResponse> {
        self.cx()
            .send_request(SetSessionConfigOptionRequest::new(
                session_id.clone(),
                SessionConfigId::from(config_id.to_string()),
                value,
            ))
            .block_task()
            .await
            .map_err(crate::AcpError::from)
    }

    /// `logout`: ends the runtime's authenticated session for this
    /// profile. The engine stops the instance's sessions first, then
    /// wipes its own credential record (task 09).
    pub async fn logout(&self) -> crate::AcpResult<()> {
        self.cx()
            .send_request(crate::schema::LogoutRequest::new())
            .block_task()
            .await
            .map_err(crate::AcpError::from)?;
        Ok(())
    }

    /// `authenticate` with a runtime-declared method id (task 09).
    pub async fn authenticate(&self, method_id: &str) -> crate::AcpResult<()> {
        self.cx()
            .send_request(crate::schema::AuthenticateRequest::new(
                crate::schema::AuthMethodId::from(method_id.to_string()),
            ))
            .block_task()
            .await
            .map_err(crate::AcpError::from)?;
        Ok(())
    }
}
