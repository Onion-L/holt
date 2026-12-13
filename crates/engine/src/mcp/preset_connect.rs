use std::{
    borrow::Cow,
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use futures::{FutureExt, StreamExt, future::BoxFuture, stream};
use holt_rpc::{
    RpcReply,
    mcp::{ConnectEvent, ConnectMcpPreset, PresetError, PresetMethod},
};
use reqwest_mcp::{
    Client, Method, StatusCode,
    header::{HeaderName, HeaderValue},
};
use rmcp::{
    model::{ClientJsonRpcMessage, ServerJsonRpcMessage, Tool},
    transport::{
        common::client_side_sse::BoxedSseResponse,
        streamable_http_client::{
            StreamableHttpClient, StreamableHttpClientTransportConfig, StreamableHttpError,
            StreamableHttpPostResponse,
        },
    },
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    BrowserHint, LiveServer, McpPool, ProbeFailure, config, connect_http, github, local,
    preset_auth::Version,
    presets::{self, Candidate, Credential, Preset, Target},
    tool_name_is_legal,
};

type Exchange = BoxFuture<'static, Result<Credential, PresetError>>;

pub(super) struct PresetHttp {
    _guard: tokio_util::sync::DropGuard,
    failure: Arc<Mutex<Option<PresetError>>>,
    owner: Option<(Weak<McpPool>, &'static str, Version)>,
    fallback: PresetError,
}

impl PresetHttp {
    fn error(&self) -> Option<PresetError> {
        *self
            .failure
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub(super) fn call_error(&self) -> String {
        match self.error() {
            Some(PresetError::AuthDenied) => {
                if let Some((pool, id, version)) = &self.owner && let Some(pool) = pool.upgrade() {
                    pool.reject_authorization(id, *version);
                }
                "MCP authorization was rejected. Check the connection in Settings. The tool call was not retried."
            }
            Some(PresetError::PermissionDenied) => "Permission denied for this MCP operation.",
            Some(PresetError::OrganizationRestricted) => "Organization policy blocks this MCP operation.",
            Some(PresetError::Timeout) => "The MCP request timed out.",
            _ => "The MCP tool call failed.",
        }.into()
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Purpose {
    Probe,
    Runtime,
}

enum Probe {
    Http {
        url: Cow<'static, str>,
        bearer: bool,
        desktop: bool,
    },
    Local(Box<local::Launch>),
}

impl Probe {
    fn endpoint_url(
        url: &'static str,
        read_only_param: Option<&'static str>,
        read_only: bool,
    ) -> Cow<'static, str> {
        match (read_only, read_only_param) {
            (true, Some(param)) => Cow::Owned(format!("{url}?{param}")),
            _ => Cow::Borrowed(url),
        }
    }

    async fn prepare(
        target: Target,
        read_only_param: Option<&'static str>,
        browser_hint: Option<BrowserHint>,
        read_only: bool,
        installing: bool,
    ) -> Result<Self, PresetError> {
        Ok(match target {
            Target::Https { url, bearer } => Self::Http {
                url: Self::endpoint_url(url, read_only_param, read_only),
                bearer,
                desktop: false,
            },
            Target::Loopback(url) => Self::Http {
                url: Cow::Borrowed(url),
                bearer: false,
                desktop: true,
            },
            Target::Local {
                command,
                args,
                env,
                node_min,
            } => Self::Local(Box::new(
                local::Launch::check(command, args, env, node_min, browser_hint, installing)
                    .await?,
            )),
        })
    }
}

impl McpPool {
    async fn authorize(
        &self,
        preset: &'static Preset,
        method: PresetMethod,
    ) -> Result<Option<(ConnectEvent, Exchange)>, PresetError> {
        match method {
            PresetMethod::Device => {
                let (event, device) = self.github_device().await?;
                Ok(Some((event, device.exchange().boxed())))
            }
            PresetMethod::Oauth => {
                let (event, login) = self.oauth_login(preset).await?;
                Ok(Some((event, login.exchange().boxed())))
            }
            _ => Ok(None),
        }
    }

    pub(crate) fn connect_preset(self: Arc<Self>, request: ConnectMcpPreset) -> RpcReply {
        let checking = stream::iter([ConnectEvent::Checking]);
        let prepare = || {
            let target = presets::resolve(&request)?;
            let preset = presets::find(&request.preset_id).ok_or(PresetError::InvalidParams)?;
            let attempt = self.attempts[request.preset_id.as_str()]
                .clone()
                .try_lock_owned()
                .map_err(|_| PresetError::Busy)?;
            self.check_install(&request.preset_id, request.expected_installation_id)?;
            Ok((attempt, preset, target))
        };
        let prepared = prepare();
        let authorization = stream::once(async move {
            let failed = |code| stream::iter([ConnectEvent::Failed { code }]).boxed();
            let (attempt, preset, target) = match prepared {
                Ok(prepared) => prepared,
                Err(code) => return failed(code),
            };
            let installing = request.expected_installation_id.is_none();
            let hint = preset
                .browser_hint
                .then(|| presets::browser_hint(preset.id))
                .flatten();
            let probe = match Probe::prepare(target, preset.read_only, hint, true, installing).await
            {
                Ok(probe) => probe,
                Err(code) => return failed(code),
            };
            let (event, exchange) = match self.authorize(preset, request.method).await {
                Ok(pair) => pair.unzip(),
                Err(code) => return failed(code),
            };
            let verification = self.verify_preset(request, attempt, probe, exchange);
            stream::iter(event)
                .chain(stream::once(verification).flatten())
                .boxed()
        });
        RpcReply::Stream(
            checking
                .chain(authorization.flatten())
                .map(|event| serde_json::json!(event))
                .boxed(),
        )
    }

    async fn verify_preset(
        self: Arc<Self>,
        request: ConnectMcpPreset,
        attempt: tokio::sync::OwnedMutexGuard<()>,
        probe: Probe,
        exchange: Option<Exchange>,
    ) -> futures::stream::BoxStream<'static, ConnectEvent> {
        let credential = match exchange {
            Some(exchange) => match exchange.await {
                Ok(credential) => Some(credential),
                Err(code) => return stream::iter([ConnectEvent::Failed { code }]).boxed(),
            },
            None => request.secret.map(|secret| match request.method {
                PresetMethod::Token => Credential::Token { token: secret },
                PresetMethod::ApiKey => Credential::ApiKey { api_key: secret },
                _ => unreachable!("preset request validated before authorization"),
            }),
        };
        let candidate = Candidate {
            method: request.method,
            credential,
            account_label: None,
        };
        let terminal = stream::once(async move {
            let _attempt = attempt;
            let result = self
                .probe_candidate(probe, candidate.credential.as_ref())
                .await
                .and_then(|names| {
                    self.install_preset(
                        &request.preset_id,
                        request.expected_installation_id,
                        candidate,
                        names.len(),
                    )?;
                    Ok(names.len())
                });
            match result {
                Ok(tool_count) => ConnectEvent::Succeeded { tool_count },
                Err(code) => ConnectEvent::Failed { code },
            }
        });
        stream::iter([ConnectEvent::Testing])
            .chain(terminal)
            .boxed()
    }

    pub(crate) async fn probe_preset(
        self: &Arc<Self>,
        id: &str,
        expected: Uuid,
    ) -> Result<Vec<String>, PresetError> {
        let (version, live, tools) = self.open_preset(id, expected).await?;
        live.shutdown().await;
        self.record_tool_count(id, version, tools.len())?;
        Ok(tools
            .into_iter()
            .map(|tool| tool.name.into_owned())
            .collect())
    }

    pub(super) async fn open_preset(
        self: &Arc<Self>,
        id: &str,
        expected: Uuid,
    ) -> Result<(Version, LiveServer, Vec<Tool>), PresetError> {
        let (version, live, tools) = self
            .open_installed(id, expected, Purpose::Probe, None)
            .await?;
        Ok((
            version,
            Arc::into_inner(live).expect("probe owns its connection"),
            tools,
        ))
    }

    pub(super) async fn open_installed(
        self: &Arc<Self>,
        id: &str,
        expected: Uuid,
        purpose: Purpose,
        override_read_only: Option<bool>,
    ) -> Result<(Version, Arc<LiveServer>, Vec<Tool>), PresetError> {
        let preset = presets::find(id).ok_or(PresetError::InvalidParams)?;
        let mut rejected = None;
        loop {
            let (installed, version, refreshed) = self.authorized(id, expected, rejected).await?;
            let slot = if purpose == Purpose::Runtime {
                Some(self.state().preset_slot(id, version)?)
            } else {
                None
            };
            let mut cache = if let Some(slot) = &slot {
                let guard = slot.live.lock().await;
                if !self.state().current(id, slot) {
                    return Err(PresetError::StaleInstallation);
                }
                Some(guard)
            } else {
                None
            };
            let target = preset
                .target(installed.method)
                .ok_or(PresetError::InvalidParams)?;
            let connect = async {
                if let Some(live) = cache.as_deref().and_then(Option::as_ref) {
                    match Self::listed(live).await {
                        Ok(tools) => return Ok((live.clone(), tools)),
                        Err(PresetError::ConnectionFailed | PresetError::DesktopUnavailable) => {}
                        Err(code) => return Err(code),
                    }
                }
                let read_only = override_read_only.or(installed.read_only).unwrap_or(false);
                let hint = preset
                    .browser_hint
                    .then(|| presets::browser_hint(preset.id))
                    .flatten();
                let probe =
                    Probe::prepare(target, preset.read_only, hint, read_only, false).await?;
                let (mut live, tools) = self
                    .connect_listed(probe, installed.credential.as_ref())
                    .await?;
                if let Some(http) = live.preset_http.as_mut()
                    && installed.credential.is_some()
                {
                    http.owner = Some((Arc::downgrade(self), preset.id, version));
                }
                Ok((Arc::new(live), tools))
            };
            let result = if matches!(target, Target::Local { .. }) {
                tokio::time::timeout(
                    Duration::from_millis(config::DEFAULT_STARTUP_TIMEOUT_MS),
                    connect,
                )
                .await
                .unwrap_or(Err(PresetError::Timeout))
            } else {
                connect.await
            };
            if let Some(slot) = &slot {
                let mut state = self.state();
                let _ = state.refresh();
                if !state.current(id, slot) {
                    return Err(PresetError::StaleInstallation);
                }
            }
            if let Some(cached) = cache.as_deref_mut() {
                *cached = result.as_ref().ok().map(|(live, _)| live.clone());
            }
            match result {
                Ok((live, tools)) => {
                    self.state().validate_version(id, version)?;
                    return Ok((version, live, tools));
                }
                Err(PresetError::AuthDenied) if installed.can_refresh() && !refreshed => {
                    rejected = Some(version);
                }
                Err(code) => {
                    if code == PresetError::AuthDenied && installed.credential.is_some() {
                        self.reject_authorization(id, version);
                    }
                    return Err(code);
                }
            }
        }
    }

    async fn probe_candidate(
        &self,
        probe: Probe,
        credential: Option<&Credential>,
    ) -> Result<Vec<String>, PresetError> {
        if let Probe::Local(launch) = probe {
            return launch.probe().await;
        }
        let (live, tools) = self.connect_listed(probe, credential).await?;
        live.shutdown().await;
        Ok(tools
            .into_iter()
            .map(|tool| tool.name.into_owned())
            .collect())
    }

    async fn connect_listed(
        &self,
        probe: Probe,
        credential: Option<&Credential>,
    ) -> Result<(LiveServer, Vec<Tool>), PresetError> {
        let live = self.connect_candidate(probe, credential).await?;
        let tools = Self::listed(&live).await?;
        Ok((live, tools))
    }

    async fn listed(live: &LiveServer) -> Result<Vec<Tool>, PresetError> {
        let startup = Duration::from_millis(config::DEFAULT_STARTUP_TIMEOUT_MS);
        let result = tokio::time::timeout(startup, live.list_tools()).await;
        if let Some(code) = live.preset_http.as_ref().and_then(PresetHttp::error) {
            return Err(code);
        }
        let tools = result.map_err(|_| PresetError::Timeout)?.map_err(|_| {
            live.preset_http
                .as_ref()
                .map_or(PresetError::ConnectionFailed, |http| http.fallback)
        })?;
        if tools.iter().any(|tool| !tool_name_is_legal(&tool.name)) {
            return Err(PresetError::InvalidToolName);
        }
        Ok(tools)
    }

    async fn connect_candidate(
        &self,
        probe: Probe,
        credential: Option<&Credential>,
    ) -> Result<LiveServer, PresetError> {
        let (url, bearer, desktop) = match probe {
            Probe::Http {
                url,
                bearer,
                desktop,
            } => (url, bearer, desktop),
            Probe::Local(launch) => return launch.connect().await,
        };
        let token = match credential {
            Some(Credential::Token { token }) => Some(token),
            Some(Credential::ApiKey { api_key }) => Some(api_key),
            Some(
                Credential::Device { access_token, .. } | Credential::Oauth { access_token, .. },
            ) => Some(access_token),
            None => None,
        };
        if bearer != token.is_some() {
            return Err(PresetError::InvalidParams);
        }
        #[cfg(test)]
        let url: Cow<'static, str> = {
            let endpoint = self
                .probe_endpoint
                .get()
                .expect("preset probe needs a loopback fixture");
            let parsed = reqwest_mcp::Url::parse(&url).unwrap();
            let suffix = match parsed.query() {
                Some(query) => format!("{}?{query}", parsed.path()),
                None => parsed.path().to_owned(),
            };
            Cow::Owned(format!("{endpoint}{suffix}"))
        };
        let startup = Duration::from_millis(config::DEFAULT_STARTUP_TIMEOUT_MS);
        let fallback = if desktop {
            PresetError::DesktopUnavailable
        } else {
            PresetError::ConnectionFailed
        };
        let failure = Arc::new(Mutex::new(None));
        let status = failure.clone();
        let retry = reqwest_mcp::retry::never().classify_fn(move |response| {
            if response.method() == Method::POST
                && let Some(code) = response.status()
                && !code.is_success()
            {
                status
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_or_insert(match code {
                        StatusCode::UNAUTHORIZED => PresetError::AuthDenied,
                        StatusCode::FORBIDDEN => PresetError::PermissionDenied,
                        StatusCode::REQUEST_TIMEOUT | StatusCode::GATEWAY_TIMEOUT => {
                            PresetError::Timeout
                        }
                        _ => fallback,
                    });
            }
            response.success()
        });
        let mut builder = Client::builder()
            .redirect(reqwest_mcp::redirect::Policy::none())
            .retry(retry)
            .timeout(startup);
        #[cfg(test)]
        if desktop {
            builder = builder.proxy(reqwest_mcp::Proxy::all("http://127.0.0.1:1").unwrap());
        }
        if desktop {
            builder = builder.no_proxy();
        }
        let cancel = CancellationToken::new();
        let _guard = cancel.clone().drop_guard();
        let client = ProbeClient {
            http: builder.build().map_err(|_| fallback)?,
            cancel,
            github: matches!(
                credential,
                Some(Credential::Device { .. } | Credential::Token { .. })
            ),
            failure: failure.clone(),
        };
        let mut transport = StreamableHttpClientTransportConfig::with_uri(url.into_owned());
        transport.auth_header = token.cloned();
        let result = connect_http(
            client,
            transport,
            startup,
            Duration::from_millis(config::DEFAULT_TOOL_TIMEOUT_MS),
        )
        .await;
        let http = PresetHttp {
            _guard,
            failure,
            owner: None,
            fallback,
        };
        if let Some(code) = http.error() {
            return Err(code);
        }
        let mut live = result.map_err(|error| match error {
            ProbeFailure::Timeout => PresetError::Timeout,
            ProbeFailure::InvalidName(_) => PresetError::InvalidToolName,
            ProbeFailure::Service(_) => fallback,
        })?;
        live.preset_http = Some(http);
        Ok(live)
    }
}

#[cfg(test)]
pub(super) mod tests;

#[derive(Clone)]
struct ProbeClient {
    http: Client,
    cancel: CancellationToken,
    github: bool,
    failure: Arc<Mutex<Option<PresetError>>>,
}

type HttpError = StreamableHttpError<reqwest_mcp::Error>;
type Headers = HashMap<HeaderName, HeaderValue>;

impl StreamableHttpClient for ProbeClient {
    type Error = reqwest_mcp::Error;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session: Option<Arc<str>>,
        auth: Option<String>,
        headers: Headers,
    ) -> Result<StreamableHttpPostResponse, HttpError> {
        let result = self
            .cancel
            .run_until_cancelled(self.http.post_message(uri, message, session, auth, headers))
            .await
            .ok_or(HttpError::TransportChannelClosed)?;
        {
            let mut failure = self.failure.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(&result, Err(HttpError::Client(error)) if error.is_timeout()) {
                failure.get_or_insert(PresetError::Timeout);
            }
            if self.github && *failure == Some(PresetError::PermissionDenied) {
                let detail = match &result {
                    Err(HttpError::InsufficientScope(error)) => {
                        error.www_authenticate_header.as_str()
                    }
                    Err(HttpError::UnexpectedServerResponse(body)) => body.as_ref(),
                    Ok(StreamableHttpPostResponse::Json(
                        ServerJsonRpcMessage::Error(message),
                        _,
                    )) => &message.error.message,
                    _ => "",
                };
                if github::organization_restricted(detail) {
                    *failure = Some(PresetError::OrganizationRestricted);
                }
            }
            if failure.is_some() {
                return Err(HttpError::TransportChannelClosed);
            }
        }
        match result.map_err(|_| HttpError::TransportChannelClosed)? {
            StreamableHttpPostResponse::Sse(events, session) => {
                Ok(StreamableHttpPostResponse::Sse(
                    events
                        .take_until(self.cancel.clone().cancelled_owned())
                        .boxed(),
                    session,
                ))
            }
            response => Ok(response),
        }
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session: Option<Arc<str>>,
        last_event: Option<String>,
        auth: Option<String>,
        headers: Headers,
    ) -> Result<BoxedSseResponse, HttpError> {
        self.cancel
            .run_until_cancelled(
                self.http
                    .get_stream(uri, session, last_event, auth, headers),
            )
            .await
            .ok_or(HttpError::TransportChannelClosed)?
            .map(|events| {
                events
                    .take_until(self.cancel.clone().cancelled_owned())
                    .boxed()
            })
            .map_err(|_| HttpError::ServerDoesNotSupportSse)
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session: Arc<str>,
        auth: Option<String>,
        headers: Headers,
    ) -> Result<(), HttpError> {
        self.cancel
            .run_until_cancelled(self.http.delete_session(uri, session, auth, headers))
            .await
            .ok_or(HttpError::TransportChannelClosed)?
            .map_err(|_| HttpError::TransportChannelClosed)
    }
}
