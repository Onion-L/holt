//! holt-acp — the ACP v1 client connection Holt drives external Agents
//! through (tech-design §3.2). This crate owns only the wire: spawning the
//! agent process with a controlled cwd/environment, the stdio JSON-RPC
//! connection, session lifecycle requests, the `session/update` event
//! stream, and the client-side handlers (permission, file write/read,
//! terminal, elicitation) an agent may call back into.
//!
//! It knows nothing about Holt chats, providers, goals, or file recovery:
//! the engine supplies an [`AcpHandler`] that maps those callbacks onto
//! Holt's permission gate and tool execution, and consumes the event
//! stream from [`AcpConnection::next_event`].

pub mod config;
pub mod connection;
pub mod events;
pub mod fs;
pub mod meta;
pub mod permissions;
pub mod session;
pub mod terminal;

pub use agent_client_protocol::v1::schema;
pub use connection::{AcpConnection, ConnectOptions, InitializeOptions};
pub use events::AcpEvent;
pub use permissions::AcpHandler;
pub use session::SessionConfig;

use std::future::Future;
use std::pin::Pin;

/// A boxed future returned by [`AcpHandler`] callbacks.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Everything that can go wrong talking to an agent process.
#[derive(Debug, thiserror::Error)]
pub enum AcpError {
    #[error("failed to spawn agent process {program}: {source}")]
    Spawn {
        program: String,
        #[source]
        source: std::io::Error,
    },
    #[error("agent connection failed: {0}")]
    Connect(String),
    #[error("agent connection closed while waiting for {what}")]
    Closed { what: &'static str },
    #[error("agent request {what} failed: {message}")]
    Request { what: &'static str, message: String },
    #[error("agent process exited during {what} with {status:?}")]
    Exited {
        what: &'static str,
        status: Option<std::process::ExitStatus>,
    },
}

impl From<agent_client_protocol::Error> for AcpError {
    fn from(error: agent_client_protocol::Error) -> Self {
        AcpError::Request {
            what: "acp",
            message: error.to_string(),
        }
    }
}

pub type AcpResult<T> = Result<T, AcpError>;
