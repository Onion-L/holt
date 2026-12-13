use std::{
    collections::HashSet,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use futures::StreamExt;
use holt_rpc::mcp::{ConnectEvent, PresetError, PresetMethod};
use oauth2::{AccessToken, RefreshToken, TokenResponse, basic::BasicTokenType, url::Origin};
use reqwest_mcp::{Client, Method, StatusCode, Url};
use rmcp::transport::auth::{
    AuthorizationManager, AuthorizationMetadata, AuthorizationMetadataSource, CredentialStore,
    InMemoryCredentialStore, OAuthClientConfig, OAuthHttpClient, OAuthHttpClientFuture,
    OAuthHttpRequest, OAuthTokenResponse, StoredCredentials,
};
use serde_json::{Value, json};
use tokio::time::{Instant, timeout_at};

use super::{
    McpPool, config,
    presets::{Credential, Preset, Target, valid_secret},
};

mod callback;
#[cfg(test)]
mod tests;

const UNAVAILABLE: PresetError = PresetError::AuthUnavailable;
const LIFETIME: Duration = Duration::from_secs(300);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy)]
enum FlowMode {
    Connect {
        resource_url: &'static str,
        resource_metadata: Option<&'static str>,
        issuers: &'static [&'static str],
    },
    Refresh {
        issuers: &'static [&'static str],
    },
}

struct DiscoveredAs {
    token_endpoint: String,
    registration_endpoint: Option<String>,
    reg_auth_method: &'static str,
}

struct OAuthTransport {
    client: Client,
    failure: OnceLock<PresetError>,
    mode: FlowMode,
    allowed: Mutex<HashSet<Origin>>,
    discovered: Mutex<Option<DiscoveredAs>>,
    #[cfg(test)]
    endpoint: String,
}

fn build_http_client() -> Result<Client, PresetError> {
    Client::builder()
        .redirect(reqwest_mcp::redirect::Policy::none())
        .timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(|_| UNAVAILABLE)
}

impl OAuthTransport {
    fn connect(
        resource_url: &'static str,
        resource_metadata: Option<&'static str>,
        issuers: &'static [&'static str],
        #[cfg(test)] endpoint: String,
    ) -> Result<Self, PresetError> {
        let initial = parse_https_url(resource_metadata.unwrap_or(resource_url))?;
        let mut allowed = HashSet::new();
        allowed.insert(initial.origin());
        Ok(Self {
            client: build_http_client()?,
            failure: OnceLock::new(),
            mode: FlowMode::Connect {
                resource_url,
                resource_metadata,
                issuers,
            },
            allowed: Mutex::new(allowed),
            discovered: Mutex::new(None),
            #[cfg(test)]
            endpoint,
        })
    }

    fn refresh(
        issuer: &str,
        issuers: &'static [&'static str],
        #[cfg(test)] endpoint: String,
    ) -> Result<Self, PresetError> {
        let issuer_url = parse_https_url(issuer)?;
        let mut allowed = HashSet::new();
        allowed.insert(issuer_url.origin());
        Ok(Self {
            client: build_http_client()?,
            failure: OnceLock::new(),
            mode: FlowMode::Refresh { issuers },
            allowed: Mutex::new(allowed),
            discovered: Mutex::new(None),
            #[cfg(test)]
            endpoint,
        })
    }

    fn error(&self, fallback: PresetError) -> PresetError {
        self.failure.get().copied().unwrap_or(fallback)
    }

    #[cfg(test)]
    fn allowed_origins(&self) -> HashSet<Origin> {
        self.allowed
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    async fn send(
        &self,
        mut request: oauth2::HttpRequest,
    ) -> Result<oauth2::HttpResponse, PresetError> {
        let uri = request.uri().to_string();
        let url = parse_https_url(&uri)?;
        let method = request.method().clone();
        if !matches!(method, Method::GET | Method::POST) {
            return Err(UNAVAILABLE);
        }
        if !self
            .allowed
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains(&url.origin())
        {
            return Err(UNAVAILABLE);
        }

        let redirect = if method == Method::POST {
            self.prepare_post(&uri, request.body_mut())?
        } else {
            None
        };

        #[cfg(test)]
        {
            request.headers_mut().insert(
                "x-test-target",
                reqwest_mcp::header::HeaderValue::from_str(&uri).expect("test oauth target header"),
            );
            let suffix = request.uri().path_and_query().map_or("/", |pq| pq.as_str());
            *request.uri_mut() = format!("{}{}", self.endpoint, suffix)
                .parse()
                .expect("test oauth endpoint uri");
        }
        let outgoing = reqwest_mcp::Request::try_from(request).map_err(|_| UNAVAILABLE)?;
        let reply = self.client.execute(outgoing).await.map_err(|error| {
            if error.is_timeout() {
                PresetError::Timeout
            } else {
                PresetError::ConnectionFailed
            }
        })?;
        let response = read_http_response(reply).await?;

        let status = response.status();
        if status.is_redirection() {
            return Err(UNAVAILABLE);
        }

        // Let rmcp fall back between PRM challenge probing / well-known OAuth
        // AS metadata / OIDC discovery when an allowed origin answers 4xx.
        if method == Method::GET
            && self.is_discovery_probe(&uri, &url)
            && status.is_client_error()
            && !matches!(
                status,
                StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
            )
        {
            return Ok(response);
        }

        let body: Value = serde_json::from_slice(response.body()).unwrap_or(Value::Null);
        if !status.is_success() || body.get("error").is_some() {
            return Err(map_oauth_error(status, body["error"].as_str()));
        }

        if method == Method::GET {
            self.validate_discovery_response(&uri, &url, &body)?;
        } else if let Some(redirect) = redirect
            && (body.get("redirect_uris") != Some(&redirect)
                || body
                    .get("token_endpoint_auth_method")
                    .is_some_and(|method| method != "none" && method != "client_secret_post"))
        {
            return Err(UNAVAILABLE);
        }

        Ok(response)
    }

    fn is_discovery_probe(&self, uri: &str, url: &Url) -> bool {
        if url.path().starts_with("/.well-known/") {
            return true;
        }
        matches!(
            self.mode,
            FlowMode::Connect {
                resource_url,
                resource_metadata: None,
                ..
            } if uri == resource_url
        )
    }

    fn prepare_post(&self, uri: &str, body: &mut Vec<u8>) -> Result<Option<Value>, PresetError> {
        let guard = self
            .discovered
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let discovered = guard.as_ref().ok_or(UNAVAILABLE)?;
        if matches!(self.mode, FlowMode::Connect { .. })
            && discovered.registration_endpoint.as_deref() == Some(uri)
        {
            let mut registration: Value = serde_json::from_slice(body).map_err(|_| UNAVAILABLE)?;
            let redirect = registration["redirect_uris"].clone();
            if discovered.reg_auth_method != "none" {
                registration["token_endpoint_auth_method"] =
                    Value::String(discovered.reg_auth_method.into());
                *body = serde_json::to_vec(&registration).map_err(|_| UNAVAILABLE)?;
            }
            Ok(Some(redirect))
        } else if uri == discovered.token_endpoint {
            Ok(None)
        } else {
            Err(UNAVAILABLE)
        }
    }

    fn validate_discovery_response(
        &self,
        uri: &str,
        url: &Url,
        body: &Value,
    ) -> Result<(), PresetError> {
        if is_as_metadata_path(url.path()) {
            let discovered = validate_as_body(url, self.mode, body)?;
            *self
                .discovered
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = Some(discovered);
            return Ok(());
        }
        if let FlowMode::Connect {
            resource_url,
            resource_metadata,
            issuers,
        } = self.mode
            && (Some(uri) == resource_metadata
                || url.path().contains("/.well-known/oauth-protected-resource")
                || uri != resource_url)
        {
            let issuer = validate_prm_body(resource_url, issuers, body)?;
            let issuer_url = parse_https_url(issuer)?;
            self.allowed
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .insert(issuer_url.origin());
        }
        Ok(())
    }
}

impl OAuthHttpClient for OAuthTransport {
    fn execute(&self, request: OAuthHttpRequest) -> OAuthHttpClientFuture<'_> {
        Box::pin(async move {
            self.send(request.request).await.map_err(|code| {
                let _ = self.failure.set(code);
                "OAuth authorization request failed".into()
            })
        })
    }
}

async fn read_http_response(
    response: reqwest_mcp::Response,
) -> Result<oauth2::HttpResponse, PresetError> {
    let mut builder = oauth2::http::Response::builder()
        .status(response.status())
        .version(response.version());
    for (name, value) in response.headers() {
        builder = builder.header(name, value);
    }
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| {
            if error.is_timeout() {
                PresetError::Timeout
            } else {
                PresetError::ConnectionFailed
            }
        })?;
        if chunk.len() > MAX_RESPONSE_BYTES - body.len() {
            return Err(UNAVAILABLE);
        }
        body.extend_from_slice(&chunk);
    }
    builder.body(body).map_err(|_| UNAVAILABLE)
}

pub(super) struct Login {
    clock: crate::Clock,
    manager: AuthorizationManager,
    transport: Arc<OAuthTransport>,
    issuer: String,
    require_iss: bool,
    client_id: String,
    client_secret: Option<String>,
    callback: callback::Listener,
    state: String,
    deadline: Instant,
}

impl McpPool {
    async fn oauth_manager(
        &self,
        preset: &'static Preset,
        resource_url: &'static str,
        transport: Arc<OAuthTransport>,
    ) -> Result<AuthorizationManager, PresetError> {
        let _ = preset;
        AuthorizationManager::new_with_oauth_http_client(resource_url, transport)
            .await
            .map_err(|_| UNAVAILABLE)
    }

    pub(super) async fn refresh_oauth(
        &self,
        preset: &'static Preset,
        credential: &Credential,
    ) -> Result<Credential, PresetError> {
        let Credential::Oauth {
            access_token,
            refresh_token: Some(refresh),
            client_id,
            client_secret,
            issuer,
            scopes,
            ..
        } = credential
        else {
            return Err(PresetError::AuthExpired);
        };
        let Some(Target::Https {
            url: resource_url,
            bearer: true,
        }) = preset.target(PresetMethod::Oauth)
        else {
            return Err(PresetError::AuthDenied);
        };
        let Some(auth) = preset.auth.as_ref() else {
            return Err(PresetError::AuthDenied);
        };
        if !auth.issuers.contains(&issuer.as_str())
            || !config::valid_server_name(client_id)
            || client_secret
                .as_deref()
                .is_some_and(|secret| !valid_secret(secret))
        {
            return Err(PresetError::AuthDenied);
        }

        let transport = Arc::new(OAuthTransport::refresh(
            issuer,
            auth.issuers,
            #[cfg(test)]
            self.oauth_endpoint(preset.id),
        )?);
        let mut metadata = fetch_issuer_metadata(&transport, issuer).await?;
        if client_secret.is_some() && supports_client_secret_post(&metadata) {
            force_client_secret_post(&mut metadata);
        }

        let mut manager = self
            .oauth_manager(preset, resource_url, transport.clone())
            .await?;
        manager.set_metadata(metadata);
        let mut client = OAuthClientConfig::new(client_id, resource_url);
        if let Some(secret) = client_secret {
            client = client.with_client_secret(secret.clone());
        }
        manager.configure_client(client).map_err(|_| UNAVAILABLE)?;

        let mut token = OAuthTokenResponse::new(
            AccessToken::new(access_token.clone()),
            BasicTokenType::Bearer,
            Default::default(),
        );
        token.set_refresh_token(Some(RefreshToken::new(refresh.clone())));
        let store = InMemoryCredentialStore::new();
        store
            .save(
                StoredCredentials::new(client_id.clone(), Some(token), scopes.clone(), None)
                    .with_issuer(Some(issuer.clone())),
            )
            .await
            .map_err(|_| UNAVAILABLE)?;
        manager.set_credential_store(store);

        let token = manager
            .refresh_token()
            .await
            .map_err(|_| transport.error(PresetError::AuthDenied))?;
        let granted = manager.get_current_scopes().await;
        if granted.iter().any(|scope| !scopes.contains(scope)) {
            return Err(PresetError::PermissionDenied);
        }
        oauth_credential(
            token,
            issuer.clone(),
            client_id.clone(),
            client_secret.clone(),
            granted,
            self.now(),
        )
    }

    pub(super) async fn oauth_login(
        &self,
        preset: &'static Preset,
    ) -> Result<(ConnectEvent, Login), PresetError> {
        let Some(Target::Https {
            url: resource_url,
            bearer: true,
        }) = preset.target(PresetMethod::Oauth)
        else {
            return Err(PresetError::InvalidParams);
        };
        let auth = preset.auth.as_ref().ok_or(PresetError::InvalidParams)?;
        if auth.issuers.is_empty() {
            return Err(PresetError::InvalidParams);
        }

        let transport = Arc::new(OAuthTransport::connect(
            resource_url,
            auth.resource_metadata,
            auth.issuers,
            #[cfg(test)]
            self.oauth_endpoint(preset.id),
        )?);
        let mut manager = self
            .oauth_manager(preset, resource_url, transport.clone())
            .await?;
        let challenge = auth
            .resource_metadata
            .map(|url| format!("Bearer resource_metadata=\"{url}\""));
        let resolution = manager
            .resolve_metadata_from_challenge(challenge.as_deref())
            .await
            .map_err(|_| transport.error(UNAVAILABLE))?;
        let mut metadata = resolution.metadata;
        if matches!(
            resolution.source,
            AuthorizationMetadataSource::LegacyEndpointFallback
        ) || transport
            .discovered
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_none()
        {
            return Err(UNAVAILABLE);
        }

        let issuer = metadata
            .issuer
            .as_deref()
            .filter(|value| auth.issuers.contains(value))
            .ok_or(UNAVAILABLE)?
            .to_owned();
        let issuer_origin = parse_https_url(&issuer)?.origin();
        let _ = validate_same_origin_url(Some(&metadata.authorization_endpoint), &issuer_origin)?;
        let _ = validate_same_origin_url(Some(&metadata.token_endpoint), &issuer_origin)?;
        let _ =
            validate_same_origin_url(metadata.registration_endpoint.as_deref(), &issuer_origin)?;
        if !supports_s256(&metadata)
            || (!supports_none(&metadata) && !supports_client_secret_post(&metadata))
        {
            return Err(UNAVAILABLE);
        }

        let supports_offline = metadata
            .scopes_supported
            .as_ref()
            .is_some_and(|list| list.iter().any(|scope| scope == "offline_access"));
        let mut scopes: Vec<&str> = auth.scopes.to_vec();
        if supports_offline && !scopes.contains(&"offline_access") {
            scopes.push("offline_access");
        }
        let require_iss = metadata
            .additional_fields
            .get("authorization_response_iss_parameter_supported")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let prefer_post_secret = supports_client_secret_post(&metadata);

        manager.set_metadata(metadata.clone());
        let callback = callback::Listener::bind().await?;
        let registration = manager
            .register_client("Holt", &callback.redirect_uri(), &scopes)
            .await
            .map_err(|_| transport.error(UNAVAILABLE))?;
        if registration
            .client_secret
            .as_deref()
            .is_some_and(|secret| !valid_secret(secret))
            || !config::valid_server_name(&registration.client_id)
        {
            return Err(UNAVAILABLE);
        }
        if registration.client_secret.is_some() && prefer_post_secret {
            force_client_secret_post(&mut metadata);
            manager.set_metadata(metadata);
            manager
                .configure_client(registration.clone())
                .map_err(|_| UNAVAILABLE)?;
        }

        let url = manager
            .get_authorization_url(&scopes)
            .await
            .map_err(|_| UNAVAILABLE)?;
        let state = Url::parse(&url)
            .map_err(|_| UNAVAILABLE)?
            .query_pairs()
            .find(|(key, _)| key == "state")
            .map(|(_, value)| value.into_owned())
            .filter(|value| !value.is_empty())
            .ok_or(UNAVAILABLE)?;
        let event = ConnectEvent::Authorizing {
            url,
            user_code: None,
            expires_at: self.now() + LIFETIME.as_secs(),
        };
        Ok((
            event,
            Login {
                clock: self.clock.clone(),
                manager,
                transport,
                issuer,
                require_iss,
                client_id: registration.client_id,
                client_secret: registration.client_secret,
                callback,
                state,
                deadline: Instant::now() + LIFETIME,
            },
        ))
    }
}

impl Login {
    pub(super) async fn exchange(self) -> Result<Credential, PresetError> {
        let (code, received_issuer) = timeout_at(
            self.deadline,
            self.callback
                .receive(&self.state, &self.issuer, self.require_iss),
        )
        .await
        .map_err(|_| PresetError::AuthExpired)??;
        if Instant::now() >= self.deadline {
            return Err(PresetError::AuthExpired);
        }
        let token = self
            .manager
            .exchange_code_for_token_with_issuer(&code, &self.state, received_issuer.as_deref())
            .await
            .map_err(|_| self.transport.error(PresetError::AuthDenied))?;
        oauth_credential(
            token,
            self.issuer,
            self.client_id,
            self.client_secret,
            self.manager.get_current_scopes().await,
            self.clock.now().timestamp().max(0) as u64,
        )
    }
}

fn oauth_credential(
    token: OAuthTokenResponse,
    issuer: String,
    client_id: String,
    client_secret: Option<String>,
    scopes: Vec<String>,
    now: u64,
) -> Result<Credential, PresetError> {
    let access_token = token.access_token().secret();
    let refresh_token = token.refresh_token().map(|token| token.secret().clone());
    if !matches!(token.token_type(), BasicTokenType::Bearer)
        || !valid_secret(access_token)
        || refresh_token
            .as_deref()
            .is_some_and(|value| !valid_secret(value))
        || scopes.iter().any(|scope| !valid_secret(scope))
    {
        return Err(PresetError::AuthDenied);
    }
    let expires_at = token
        .expires_in()
        .map(|ttl| {
            now.checked_add(ttl.as_secs())
                .filter(|expiry| *expiry > now)
                .ok_or(PresetError::AuthExpired)
        })
        .transpose()?;
    Ok(Credential::Oauth {
        access_token: access_token.clone(),
        refresh_token,
        expires_at,
        issuer,
        client_id,
        client_secret,
        scopes,
    })
}

fn parse_https_url(raw: &str) -> Result<Url, PresetError> {
    let url = Url::parse(raw).map_err(|_| UNAVAILABLE)?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.host_str().is_none()
    {
        return Err(UNAVAILABLE);
    }
    Ok(url)
}

fn validate_same_origin_url(raw: Option<&str>, expected: &Origin) -> Result<String, PresetError> {
    let raw = raw.ok_or(UNAVAILABLE)?;
    let url = parse_https_url(raw)?;
    if &url.origin() != expected {
        return Err(UNAVAILABLE);
    }
    Ok(raw.to_owned())
}

fn is_as_metadata_path(path: &str) -> bool {
    path.contains("/.well-known/oauth-authorization-server")
        || path.contains("/.well-known/openid-configuration")
}

fn validate_prm_body<'a>(
    resource_url: &str,
    issuers: &'static [&'static str],
    body: &'a Value,
) -> Result<&'a str, PresetError> {
    if body.get("resource").and_then(Value::as_str) != Some(resource_url) {
        return Err(UNAVAILABLE);
    }
    let server = body
        .get("authorization_server")
        .filter(|value| !value.is_null())
        .and_then(Value::as_str)
        .or_else(|| {
            body.get("authorization_servers")
                .and_then(Value::as_array)
                .and_then(|list| list.first())
                .and_then(Value::as_str)
        })
        .ok_or(UNAVAILABLE)?;
    if !issuers.contains(&server) {
        return Err(UNAVAILABLE);
    }
    Ok(server)
}

fn validate_as_body(url: &Url, mode: FlowMode, body: &Value) -> Result<DiscoveredAs, PresetError> {
    let issuers = match mode {
        FlowMode::Connect { issuers, .. } | FlowMode::Refresh { issuers } => issuers,
    };
    let issuer = body
        .get("issuer")
        .and_then(Value::as_str)
        .filter(|value| issuers.contains(value))
        .ok_or(UNAVAILABLE)?;
    let issuer_origin = parse_https_url(issuer)?.origin();
    if url.origin() != issuer_origin {
        return Err(UNAVAILABLE);
    }
    let _authorization_endpoint = validate_same_origin_url(
        body.get("authorization_endpoint").and_then(Value::as_str),
        &issuer_origin,
    )?;
    let token_endpoint = validate_same_origin_url(
        body.get("token_endpoint").and_then(Value::as_str),
        &issuer_origin,
    )?;
    let registration_endpoint = body
        .get("registration_endpoint")
        .filter(|value| !value.is_null())
        .map(|value| validate_same_origin_url(value.as_str(), &issuer_origin))
        .transpose()?;

    let reg_auth_method = if matches!(mode, FlowMode::Connect { .. }) {
        if registration_endpoint.is_none() {
            return Err(UNAVAILABLE);
        }
        let s256 = body
            .get("code_challenge_methods_supported")
            .and_then(Value::as_array)
            .is_some_and(|methods| methods.iter().any(|method| method == "S256"));
        if !s256 {
            return Err(UNAVAILABLE);
        }
        let methods = body
            .get("token_endpoint_auth_methods_supported")
            .and_then(Value::as_array)
            .ok_or(UNAVAILABLE)?;
        if methods.iter().any(|method| method == "none") {
            "none"
        } else if methods.iter().any(|method| method == "client_secret_post") {
            "client_secret_post"
        } else {
            return Err(UNAVAILABLE);
        }
    } else {
        "none"
    };

    Ok(DiscoveredAs {
        token_endpoint,
        registration_endpoint,
        reg_auth_method,
    })
}

fn map_oauth_error(status: StatusCode, error: Option<&str>) -> PresetError {
    match (status, error) {
        (StatusCode::REQUEST_TIMEOUT | StatusCode::GATEWAY_TIMEOUT, _) => PresetError::Timeout,
        (StatusCode::TOO_MANY_REQUESTS, _) => PresetError::ConnectionFailed,
        (status, _) if status.is_server_error() => PresetError::ConnectionFailed,
        (_, Some("server_error" | "temporarily_unavailable")) => PresetError::ConnectionFailed,
        (_, Some("invalid_scope" | "insufficient_scope")) => PresetError::PermissionDenied,
        (
            _,
            Some(
                "access_denied"
                | "invalid_grant"
                | "invalid_client"
                | "invalid_token"
                | "unauthorized_client"
                | "unsupported_grant_type",
            ),
        ) => PresetError::AuthDenied,
        (StatusCode::FORBIDDEN, _) => PresetError::PermissionDenied,
        (StatusCode::UNAUTHORIZED, _) => PresetError::AuthDenied,
        _ => UNAVAILABLE,
    }
}

async fn fetch_issuer_metadata(
    transport: &OAuthTransport,
    issuer: &str,
) -> Result<AuthorizationMetadata, PresetError> {
    let issuer_url = parse_https_url(issuer)?;
    for candidate in issuer_metadata_urls(&issuer_url) {
        let request = oauth2::http::Request::builder()
            .method("GET")
            .uri(&candidate)
            .body(Vec::new())
            .map_err(|_| UNAVAILABLE)?;
        let response = transport.send(request).await?;
        if response.status() == StatusCode::OK
            && let Ok(metadata) = serde_json::from_slice::<AuthorizationMetadata>(response.body())
        {
            return Ok(metadata);
        }
    }
    Err(UNAVAILABLE)
}

fn issuer_metadata_urls(issuer: &Url) -> Vec<String> {
    let path = issuer.path().trim_matches('/');
    if path.is_empty() {
        let base = issuer.as_str().trim_end_matches('/');
        vec![
            format!("{base}/.well-known/oauth-authorization-server"),
            format!("{base}/.well-known/openid-configuration"),
        ]
    } else {
        let origin = issuer.origin().ascii_serialization();
        vec![
            format!("{origin}/.well-known/oauth-authorization-server/{path}"),
            format!("{origin}/.well-known/openid-configuration/{path}"),
            format!("{origin}/{path}/.well-known/openid-configuration"),
        ]
    }
}

fn supports_s256(metadata: &AuthorizationMetadata) -> bool {
    metadata
        .code_challenge_methods_supported
        .as_ref()
        .is_some_and(|methods| methods.iter().any(|method| method == "S256"))
}

fn supports_auth_method(metadata: &AuthorizationMetadata, target: &str) -> bool {
    metadata
        .additional_fields
        .get("token_endpoint_auth_methods_supported")
        .and_then(Value::as_array)
        .is_some_and(|methods| methods.iter().any(|method| method == target))
}

fn supports_none(metadata: &AuthorizationMetadata) -> bool {
    supports_auth_method(metadata, "none")
}

fn supports_client_secret_post(metadata: &AuthorizationMetadata) -> bool {
    supports_auth_method(metadata, "client_secret_post")
}

fn force_client_secret_post(metadata: &mut AuthorizationMetadata) {
    metadata.additional_fields.insert(
        "token_endpoint_auth_methods_supported".into(),
        json!(["client_secret_post"]),
    );
}
