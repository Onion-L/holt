use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
    time::Duration,
};

use futures::{StreamExt, stream};
use holt_rpc::{
    RpcReply,
    mcp::{ConnectEvent, ConnectMcpPreset, PresetError, PresetMethod},
};
use reqwest_mcp::{
    Client, Method, StatusCode,
    header::{HeaderName, HeaderValue},
};
use rmcp::{
    model::ClientJsonRpcMessage,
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
    McpPool, ProbeFailure, config, connect_http, playwright,
    presets::{self, Candidate, Credential, Target},
    probe_connected,
};

fn candidate(request: &mut ConnectMcpPreset) -> Result<Candidate, PresetError> {
    let credential = match request.method {
        PresetMethod::Token => Some(Credential::Token {
            token: request.secret.take().ok_or(PresetError::InvalidParams)?,
        }),
        PresetMethod::ApiKey => Some(Credential::ApiKey {
            api_key: request.secret.take().ok_or(PresetError::InvalidParams)?,
        }),
        PresetMethod::Desktop | PresetMethod::Direct | PresetMethod::Local => None,
        PresetMethod::Device | PresetMethod::Oauth => {
            return Err(PresetError::MethodUnavailable);
        }
    };
    Ok(Candidate {
        method: request.method,
        credential,
        account_label: None,
    })
}

enum Probe {
    Http {
        url: &'static str,
        bearer: bool,
        desktop: bool,
    },
    Local(Box<playwright::Launch>),
}

impl Probe {
    async fn prepare(target: Target, installing: bool) -> Result<Self, PresetError> {
        Ok(match target {
            Target::Https { url, bearer } => Self::Http {
                url,
                bearer,
                desktop: false,
            },
            Target::Loopback(url) => Self::Http {
                url,
                bearer: false,
                desktop: true,
            },
            Target::Local { command, args } => Self::Local(Box::new(
                playwright::Launch::check(command, args, installing).await?,
            )),
        })
    }
}

impl McpPool {
    pub(crate) fn connect_preset(self: Arc<Self>, mut request: ConnectMcpPreset) -> RpcReply {
        let checking = stream::iter([ConnectEvent::Checking]);
        let mut prepare = || {
            let target = presets::resolve(&request)?;
            let attempt = self.attempts[request.preset_id.as_str()]
                .clone()
                .try_lock_owned()
                .map_err(|_| PresetError::Busy)?;
            self.check_install(&request.preset_id, request.expected_installation_id)?;
            Ok((attempt, target, candidate(&mut request)?))
        };
        let prepared = prepare();
        let verification = stream::once(async move {
            let failed = |code| stream::iter([ConnectEvent::Failed { code }]).boxed();
            let (attempt, target, candidate) = match prepared {
                Ok(prepared) => prepared,
                Err(code) => return failed(code),
            };
            let installing = request.expected_installation_id.is_none();
            let probe = match Probe::prepare(target, installing).await {
                Ok(probe) => probe,
                Err(code) => return failed(code),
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
        });
        RpcReply::Stream(
            checking
                .chain(verification.flatten())
                .map(|event| serde_json::json!(event))
                .boxed(),
        )
    }

    pub(crate) async fn probe_preset(
        &self,
        id: &str,
        expected: Uuid,
    ) -> Result<Vec<String>, PresetError> {
        let installed = self.probe_installation(id, expected)?;
        let target = presets::find(id)
            .and_then(|preset| preset.target(installed.method))
            .ok_or(PresetError::InvalidParams)?;
        let probe = Probe::prepare(target, false).await?;
        let names = self
            .probe_candidate(probe, installed.credential.as_ref())
            .await?;
        self.record_tool_count(id, expected, names.len())?;
        Ok(names)
    }

    async fn probe_candidate(
        &self,
        probe: Probe,
        credential: Option<&Credential>,
    ) -> Result<Vec<String>, PresetError> {
        let (url, bearer, desktop) = match probe {
            Probe::Http {
                url,
                bearer,
                desktop,
            } => (url, bearer, desktop),
            Probe::Local(launch) => return launch.probe().await,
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
        let url = {
            let endpoint = self
                .probe_endpoint
                .get()
                .expect("preset probe needs a loopback fixture");
            format!(
                "{}{}",
                endpoint,
                reqwest_mcp::Url::parse(url).unwrap().path()
            )
        };
        let startup = Duration::from_millis(config::DEFAULT_STARTUP_TIMEOUT_MS);
        let fallback = if desktop {
            PresetError::DesktopUnavailable
        } else {
            PresetError::ConnectionFailed
        };
        let failure = Arc::new(OnceLock::new());
        let status = failure.clone();
        let retry = reqwest_mcp::retry::never().classify_fn(move |response| {
            if response.method() == Method::POST
                && let Some(code) = response.status()
                && !code.is_success()
            {
                let _ = status.set(match code {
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
            failure: failure.clone(),
        };
        let mut transport = StreamableHttpClientTransportConfig::with_uri(url.to_owned());
        transport.auth_header = token.cloned();
        let result = async {
            let live = connect_http(
                client,
                transport,
                startup,
                Duration::from_millis(config::DEFAULT_TOOL_TIMEOUT_MS),
            )
            .await?;
            probe_connected(live, startup).await
        }
        .await;
        if let Some(code) = failure.get() {
            return Err(*code);
        }
        result.map_err(|error| match error {
            ProbeFailure::Timeout => PresetError::Timeout,
            ProbeFailure::InvalidName(_) => PresetError::InvalidToolName,
            ProbeFailure::Service(_) => fallback,
        })
    }
}

#[cfg(test)]
mod tests;

#[derive(Clone)]
struct ProbeClient {
    http: Client,
    cancel: CancellationToken,
    failure: Arc<OnceLock<PresetError>>,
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
        if matches!(&result, Err(HttpError::Client(error)) if error.is_timeout()) {
            let _ = self.failure.set(PresetError::Timeout);
        }
        if self.failure.get().is_some() {
            return Err(HttpError::TransportChannelClosed);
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
