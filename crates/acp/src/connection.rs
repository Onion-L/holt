//! One ACP stdio connection to an agent process.
//!
//! The process is spawned here — not by the SDK's process helper — so the
//! caller controls cwd, the full environment (the engine scrubs ambient
//! credentials and injects only the chosen instance's), and shutdown:
//! dropping the connection kills the child (`kill_on_drop`) and signals
//! the dispatch loop to finish. stdout/stdin carry JSON-RPC only; the
//! child's stderr goes to `/dev/null` (profile logging is the engine's
//! runtime concern, task 06).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::{Agent, ByteStreams, Client};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use crate::config::AgentIdentity;
use crate::events::AcpEvent;
use crate::permissions::AcpHandler;
use agent_client_protocol::schema::ProtocolVersion;

use crate::schema::{
    AuthCapabilities, ClientCapabilities, ElicitationCapabilities, FileSystemCapabilities,
    Implementation, InitializeRequest, InitializeResponse,
};
use crate::{AcpError, AcpResult};

/// What to run and where.
#[derive(Debug, Clone)]
pub struct ConnectOptions {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    /// The child's complete environment (the caller scrubs/sets it; the
    /// child does not inherit this process's environment).
    pub env: BTreeMap<String, String>,
    /// How long to wait for the connection machinery to come up before
    /// declaring the spawn failed.
    pub startup_timeout: Duration,
}

impl ConnectOptions {
    pub fn new(program: impl Into<PathBuf>, cwd: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: cwd.into(),
            env: BTreeMap::new(),
            startup_timeout: Duration::from_secs(15),
        }
    }
    pub fn args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.args = args.into_iter().map(Into::into).collect();
        self
    }
    pub fn env(mut self, env: BTreeMap<String, String>) -> Self {
        self.env = env;
        self
    }
    pub fn startup_timeout(mut self, timeout: Duration) -> Self {
        self.startup_timeout = timeout;
        self
    }
}

/// What to declare in `initialize`: Holt's real client identity (never a
/// spoofed editor identity, REQ-19) and which client callbacks this
/// connection actually serves.
#[derive(Debug, Clone)]
pub struct InitializeOptions {
    pub client_name: String,
    pub client_version: String,
    pub read_text_file: bool,
    pub write_text_file: bool,
    pub terminal: bool,
    pub elicitation: bool,
}

impl Default for InitializeOptions {
    fn default() -> Self {
        Self {
            client_name: "holt".into(),
            client_version: env!("CARGO_PKG_VERSION").into(),
            read_text_file: false,
            write_text_file: false,
            terminal: false,
            elicitation: false,
        }
    }
}

impl InitializeOptions {
    pub fn full_client() -> Self {
        Self {
            read_text_file: true,
            write_text_file: true,
            terminal: true,
            elicitation: true,
            ..Self::default()
        }
    }

    fn capabilities(&self) -> ClientCapabilities {
        ClientCapabilities::new()
            .fs(FileSystemCapabilities::new()
                .read_text_file(self.read_text_file)
                .write_text_file(self.write_text_file))
            .terminal(self.terminal)
            .elicitation(if self.elicitation {
                Some(ElicitationCapabilities::new())
            } else {
                None
            })
            .auth(AuthCapabilities::new())
    }
}

/// A live ACP connection. Owns the child process, the dispatch task, and
/// the buffered `session/update` stream.
pub struct AcpConnection {
    cx: ConnectionTo<Agent>,
    child: tokio::sync::Mutex<Child>,
    driver: Arc<tokio::sync::Mutex<Option<JoinHandle<agent_client_protocol::Result<()>>>>>,
    shutdown: Arc<std::sync::Mutex<Option<oneshot::Sender<()>>>>,
    events: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<AcpEvent>>>,
    identity: Option<AgentIdentity>,
}

impl AcpConnection {
    /// Spawns the agent and starts the dispatch loop with `handler`
    /// serving every client callback. `initialize` is a separate step so
    /// probes can inspect the response before committing to a session.
    pub async fn connect(options: ConnectOptions, handler: Arc<dyn AcpHandler>) -> AcpResult<Self> {
        let mut command = Command::new(&options.program);
        command
            .args(&options.args)
            .current_dir(&options.cwd)
            .env_clear()
            .envs(&options.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command.spawn().map_err(|source| AcpError::Spawn {
            program: options.program.display().to_string(),
            source,
        })?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let transport = ByteStreams::new(stdin.compat_write(), stdout.compat());

        let (event_tx, event_rx) = mpsc::unbounded_channel::<AcpEvent>();
        let (ready_tx, ready_rx) = oneshot::channel::<ConnectionTo<Agent>>();
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let mut shutdown_rx = Some(shutdown_rx);

        let permission_handler = handler.clone();
        let write_handler = handler.clone();
        let read_handler = handler.clone();
        let create_term_handler = handler.clone();
        let output_term_handler = handler.clone();
        let wait_term_handler = handler.clone();
        let kill_term_handler = handler.clone();
        let release_term_handler = handler.clone();
        let elicitation_handler = handler.clone();

        let builder = Client
            .v1()
            .on_receive_notification(
                async move |notification: crate::schema::SessionNotification, _cx| {
                    let _ = event_tx.send(AcpEvent::from(notification));
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .on_receive_request(
                async move |request: crate::schema::RequestPermissionRequest, responder, _cx| {
                    let response = permission_handler.permission(request).await;
                    responder.respond(response)
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: crate::schema::WriteTextFileRequest, responder, _cx| {
                    match write_handler.write_text_file(request).await {
                        Ok(response) => responder.respond(response),
                        Err(message) => responder.respond_with_internal_error(message),
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: crate::schema::ReadTextFileRequest, responder, _cx| {
                    match read_handler.read_text_file(request).await {
                        Ok(response) => responder.respond(response),
                        Err(message) => responder.respond_with_internal_error(message),
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: crate::schema::CreateTerminalRequest, responder, _cx| {
                    match create_term_handler.create_terminal(request).await {
                        Ok(response) => responder.respond(response),
                        Err(message) => responder.respond_with_internal_error(message),
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: crate::schema::TerminalOutputRequest, responder, _cx| {
                    match output_term_handler.terminal_output(request).await {
                        Ok(response) => responder.respond(response),
                        Err(message) => responder.respond_with_internal_error(message),
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: crate::schema::WaitForTerminalExitRequest, responder, _cx| {
                    match wait_term_handler.wait_for_terminal_exit(request).await {
                        Ok(response) => responder.respond(response),
                        Err(message) => responder.respond_with_internal_error(message),
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: crate::schema::KillTerminalRequest, responder, _cx| {
                    match kill_term_handler.kill_terminal(request).await {
                        Ok(response) => responder.respond(response),
                        Err(message) => responder.respond_with_internal_error(message),
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: crate::schema::ReleaseTerminalRequest, responder, _cx| {
                    match release_term_handler.release_terminal(request).await {
                        Ok(response) => responder.respond(response),
                        Err(message) => responder.respond_with_internal_error(message),
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: crate::schema::CreateElicitationRequest, responder, _cx| {
                    match elicitation_handler.create_elicitation(request).await {
                        Ok(response) => responder.respond(response),
                        Err(message) => responder.respond_with_internal_error(message),
                    }
                },
                agent_client_protocol::on_receive_request!(),
            );

        let driver = tokio::spawn(async move {
            builder
                .connect_with(transport, async move |cx: ConnectionTo<Agent>| {
                    let _ = ready_tx.send(cx);
                    if let Some(rx) = shutdown_rx.take() {
                        let _ = rx.await;
                    }
                    Ok(())
                })
                .await
        });

        let cx = match tokio::time::timeout(options.startup_timeout, ready_rx).await {
            Ok(Ok(cx)) => cx,
            Ok(Err(_)) => {
                return Err(AcpError::Connect(
                    "agent connection closed before becoming ready".into(),
                ));
            }
            Err(_) => {
                return Err(AcpError::Connect(format!(
                    "agent did not become ready within {:?}",
                    options.startup_timeout
                )));
            }
        };

        Ok(Self {
            cx,
            child: tokio::sync::Mutex::new(child),
            driver: Arc::new(tokio::sync::Mutex::new(Some(driver))),
            shutdown: Arc::new(std::sync::Mutex::new(Some(shutdown_tx))),
            events: Arc::new(tokio::sync::Mutex::new(event_rx)),
            identity: None,
        })
    }

    /// Sends `initialize` with Holt's real client identity and records
    /// the agent's declared capabilities for later admission checks.
    pub async fn initialize(
        &mut self,
        options: &InitializeOptions,
    ) -> AcpResult<InitializeResponse> {
        let request = InitializeRequest::new(ProtocolVersion::V1)
            .client_capabilities(options.capabilities())
            .client_info(Implementation::new(
                options.client_name.clone(),
                options.client_version.clone(),
            ));
        let response: InitializeResponse = self
            .cx
            .send_request(request)
            .block_task()
            .await
            .map_err(AcpError::from)?;
        self.identity = Some(AgentIdentity::from(&response));
        Ok(response)
    }

    /// The identity recorded by [`Self::initialize`], when it has run.
    pub fn identity(&self) -> Option<&AgentIdentity> {
        self.identity.as_ref()
    }

    /// The live connection handle, for callers issuing requests the
    /// typed wrappers in `session.rs` do not cover.
    pub fn cx(&self) -> &ConnectionTo<Agent> {
        &self.cx
    }

    /// The next `session/update` event, or `None` once the agent closed
    /// the stream (process exit / EOF). Events arrive in wire order.
    /// `&self` so an executor sharing the connection (session manager)
    /// can consume the stream; concurrent callers serialize on the
    /// receiver lock — there is only ever one turn consuming at a time.
    pub async fn next_event(&self) -> Option<AcpEvent> {
        self.events.lock().await.recv().await
    }

    /// Whether the agent process is still running.
    pub fn is_alive(&self) -> bool {
        match self.child.try_lock() {
            Ok(mut child) => matches!(child.try_wait(), Ok(None)),
            // Locked means a kill/reap is in flight on this handle.
            Err(_) => false,
        }
    }

    /// The agent process id, for process-tree management by the caller.
    pub fn child_pid(&self) -> Option<u32> {
        self.child.try_lock().ok().and_then(|child| child.id())
    }

    /// Graceful shutdown: signal the dispatch loop, wait briefly for the
    /// driver, then kill and reap the child. Idempotent-ish: a second
    /// call just reaps.
    /// Signals the dispatch loop to finish without taking `&mut` — the
    /// auth manager's cancel path races a live `authenticate` on this
    /// connection. The driver then ends and pending requests resolve as
    /// closed; combine with [`Self::shutdown`] to also reap the child.
    pub fn request_close(&self) {
        if let Ok(mut slot) = self.shutdown.lock()
            && let Some(tx) = slot.take()
        {
            let _ = tx.send(());
        }
    }

    pub async fn shutdown(&self) {
        self.request_close();
        if let Some(driver) = self.driver.lock().await.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), driver).await;
        }
        self.kill_and_reap().await;
    }

    async fn kill_and_reap(&self) {
        // Held across kill/wait awaits on this one child handle; no
        // other path locks it while awaiting, and tries from
        // `is_alive` simply observe the locked child briefly.
        let mut child = self.child.lock().await;
        let _ = child.kill().await;
        let _ = child.wait().await;
    }

    /// Kills the child without waiting for the dispatch loop (crash-path
    /// cleanup). The driver observes EOF and ends on its own.
    pub async fn terminate(&self) {
        self.request_close();
        self.kill_and_reap().await;
        if let Some(driver) = self.driver.lock().await.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), driver).await;
        }
    }
}

impl Drop for AcpConnection {
    fn drop(&mut self) {
        self.request_close();
        if let Ok(mut slot) = self.driver.try_lock()
            && let Some(driver) = slot.take()
        {
            driver.abort();
        }
        // `kill_on_drop` on the Child handles the process itself.
    }
}

/// Convenience for probes: connect, initialize, shut down, and report the
/// identity — never runs a Turn. Used by the runtime compatibility check
/// (task 06) and the contract tests (task 36).
pub async fn probe(
    options: ConnectOptions,
    initialize: &InitializeOptions,
) -> AcpResult<InitializeResponse> {
    let mut connection =
        AcpConnection::connect(options, Arc::new(crate::permissions::DenyAllHandler)).await?;
    let response = connection.initialize(initialize).await;
    connection.shutdown().await;
    response
}

/// The path the caller asserts exists before spawning (spawn errors name
/// the program either way; this keeps probe failures early and clear).
pub fn require_program(path: &Path) -> AcpResult<()> {
    if path.is_file() {
        Ok(())
    } else {
        Err(AcpError::Connect(format!(
            "agent program not found at {}",
            path.display()
        )))
    }
}
