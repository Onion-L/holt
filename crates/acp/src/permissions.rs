//! The client-side callbacks an agent may invoke on Holt: permission
//! requests, file read/write routed through the client, terminal control,
//! and elicitation (structured questions). The engine implements this
//! trait by mapping every callback onto Holt's single `CallPolicy`
//! (authorize → record intent → capture → execute), so an external agent
//! cannot reach a side effect Holt has not seen (tech-design §3.8).

use crate::BoxFuture;
use crate::schema::{
    CreateElicitationRequest, CreateElicitationResponse, CreateTerminalRequest,
    CreateTerminalResponse, KillTerminalRequest, KillTerminalResponse, PermissionOptionKind,
    ReadTextFileRequest, ReadTextFileResponse, ReleaseTerminalRequest, ReleaseTerminalResponse,
    RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
    SelectedPermissionOutcome, TerminalOutputRequest, TerminalOutputResponse,
    WaitForTerminalExitRequest, WaitForTerminalExitResponse, WriteTextFileRequest,
    WriteTextFileResponse,
};

/// Builds the `Selected` permission response for the narrowest allow
/// option the agent offered, by option *kind* — never by position or
/// display name. `allow_once` is preferred over `allow_always`; Holt's
/// engine never answers `allow_always` to a native agent in full-access
/// mode (tech-design §3.8), it passes `auto` explicitly instead.
pub fn allow_response(request: &RequestPermissionRequest, auto: bool) -> RequestPermissionResponse {
    let kinds: &[PermissionOptionKind] = if auto {
        &[PermissionOptionKind::AllowOnce]
    } else {
        &[
            PermissionOptionKind::AllowOnce,
            PermissionOptionKind::AllowAlways,
        ]
    };
    let chosen = kinds.iter().find_map(|kind| {
        request
            .options
            .iter()
            .find(|option| &option.kind == kind)
            .map(|option| option.option_id.clone())
    });
    match chosen {
        Some(option_id) => RequestPermissionResponse::new(RequestPermissionOutcome::Selected(
            SelectedPermissionOutcome::new(option_id),
        )),
        None => deny_response(),
    }
}

/// The rejection response: the agent reads a denial, not a transport
/// failure, and may change course within the same Turn (REQ-32).
pub fn deny_response() -> RequestPermissionResponse {
    RequestPermissionResponse::new(RequestPermissionOutcome::Cancelled)
}

/// Callbacks into the embedding client. Every method has a deny-by-default
/// implementation on [`DenyAllHandler`]; the engine overrides the ones it
/// serves. Returning `Err(String)` from an fs/terminal callback answers
/// the agent with a JSON-RPC error it can surface to its loop.
pub trait AcpHandler: Send + Sync + 'static {
    fn permission<'a>(
        &'a self,
        request: RequestPermissionRequest,
    ) -> BoxFuture<'a, RequestPermissionResponse>;
    fn write_text_file<'a>(
        &'a self,
        request: WriteTextFileRequest,
    ) -> BoxFuture<'a, Result<WriteTextFileResponse, String>>;
    fn read_text_file<'a>(
        &'a self,
        request: ReadTextFileRequest,
    ) -> BoxFuture<'a, Result<ReadTextFileResponse, String>>;
    fn create_terminal<'a>(
        &'a self,
        request: CreateTerminalRequest,
    ) -> BoxFuture<'a, Result<CreateTerminalResponse, String>>;
    fn terminal_output<'a>(
        &'a self,
        request: TerminalOutputRequest,
    ) -> BoxFuture<'a, Result<TerminalOutputResponse, String>>;
    fn wait_for_terminal_exit<'a>(
        &'a self,
        request: WaitForTerminalExitRequest,
    ) -> BoxFuture<'a, Result<WaitForTerminalExitResponse, String>>;
    fn kill_terminal<'a>(
        &'a self,
        request: KillTerminalRequest,
    ) -> BoxFuture<'a, Result<KillTerminalResponse, String>>;
    fn release_terminal<'a>(
        &'a self,
        request: ReleaseTerminalRequest,
    ) -> BoxFuture<'a, Result<ReleaseTerminalResponse, String>>;
    fn create_elicitation<'a>(
        &'a self,
        request: CreateElicitationRequest,
    ) -> BoxFuture<'a, Result<CreateElicitationResponse, String>>;
}

/// A handler that refuses everything. Used when a connection is opened
/// only to probe capabilities or list models (no Turn is running), so an
/// agent that nevertheless asks gets an explicit denial on the wire
/// instead of a missing-method error.
#[derive(Debug, Default, Clone, Copy)]
pub struct DenyAllHandler;

fn unsupported<T>(what: &str) -> Result<T, String> {
    Err(format!(
        "holt client does not serve {what} on this connection"
    ))
}

impl AcpHandler for DenyAllHandler {
    fn permission<'a>(
        &'a self,
        _request: RequestPermissionRequest,
    ) -> BoxFuture<'a, RequestPermissionResponse> {
        Box::pin(async { deny_response() })
    }
    fn write_text_file<'a>(
        &'a self,
        _request: WriteTextFileRequest,
    ) -> BoxFuture<'a, Result<WriteTextFileResponse, String>> {
        Box::pin(async { unsupported("fs/write_text_file") })
    }
    fn read_text_file<'a>(
        &'a self,
        _request: ReadTextFileRequest,
    ) -> BoxFuture<'a, Result<ReadTextFileResponse, String>> {
        Box::pin(async { unsupported("fs/read_text_file") })
    }
    fn create_terminal<'a>(
        &'a self,
        _request: CreateTerminalRequest,
    ) -> BoxFuture<'a, Result<CreateTerminalResponse, String>> {
        Box::pin(async { unsupported("terminal/create") })
    }
    fn terminal_output<'a>(
        &'a self,
        _request: TerminalOutputRequest,
    ) -> BoxFuture<'a, Result<TerminalOutputResponse, String>> {
        Box::pin(async { unsupported("terminal/output") })
    }
    fn wait_for_terminal_exit<'a>(
        &'a self,
        _request: WaitForTerminalExitRequest,
    ) -> BoxFuture<'a, Result<WaitForTerminalExitResponse, String>> {
        Box::pin(async { unsupported("terminal/wait_for_exit") })
    }
    fn kill_terminal<'a>(
        &'a self,
        _request: KillTerminalRequest,
    ) -> BoxFuture<'a, Result<KillTerminalResponse, String>> {
        Box::pin(async { unsupported("terminal/kill") })
    }
    fn release_terminal<'a>(
        &'a self,
        _request: ReleaseTerminalRequest,
    ) -> BoxFuture<'a, Result<ReleaseTerminalResponse, String>> {
        Box::pin(async { unsupported("terminal/release") })
    }
    fn create_elicitation<'a>(
        &'a self,
        _request: CreateElicitationRequest,
    ) -> BoxFuture<'a, Result<CreateElicitationResponse, String>> {
        Box::pin(async { unsupported("elicitation/create") })
    }
}
