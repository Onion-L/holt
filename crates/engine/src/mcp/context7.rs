use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};

use holt_rpc::mcp::{ConnectEvent, PresetError};
use oauth2::{AccessToken, RefreshToken, TokenResponse, basic::BasicTokenType};
use reqwest_mcp::{Method, StatusCode, Url};
use rmcp::transport::auth::{
    AuthorizationManager, AuthorizationMetadata, AuthorizationMetadataSource, CredentialStore,
    InMemoryCredentialStore, OAuthHttpClient, OAuthHttpClientFuture, OAuthHttpRedirectPolicy,
    OAuthHttpRequest, OAuthTokenResponse, StoredCredentials, default_oauth_http_client,
};
use serde_json::Value;
use tokio::time::{Instant, timeout_at};

use super::{
    McpPool, config,
    presets::{CONTEXT7_ISSUER as ISSUER, CONTEXT7_RESOURCE as RESOURCE, Credential, valid_secret},
};

mod callback;
#[cfg(test)]
mod tests;

const RESOURCE_METADATA: &str =
    "https://mcp.context7.com/.well-known/oauth-protected-resource/mcp/oauth";
const ISSUER_METADATA: &str = "https://clerk.context7.com/.well-known/oauth-authorization-server";
const REGISTER: &str = "https://clerk.context7.com/oauth/register";
const AUTHORIZE: &str = "https://clerk.context7.com/oauth/authorize";
const TOKEN: &str = "https://clerk.context7.com/oauth/token";
const UNAVAILABLE: PresetError = PresetError::Context7OauthUnavailable;
const LIFETIME: Duration = Duration::from_secs(300);

struct OAuthTransport {
    client: Box<dyn OAuthHttpClient>,
    failure: OnceLock<PresetError>,
    #[cfg(test)]
    endpoint: String,
}

impl OAuthTransport {
    fn error(&self, fallback: PresetError) -> PresetError {
        self.failure.get().copied().unwrap_or(fallback)
    }

    async fn send(
        &self,
        mut request: OAuthHttpRequest,
    ) -> Result<oauth2::HttpResponse, PresetError> {
        let uri = request.request.uri().to_string();
        match (request.request.method(), uri.as_str()) {
            (&Method::GET, RESOURCE_METADATA | ISSUER_METADATA)
            | (&Method::POST, REGISTER | TOKEN) => {}
            _ => return Err(UNAVAILABLE),
        }
        let redirect = if uri == REGISTER {
            let registration: Value =
                serde_json::from_slice(request.request.body()).map_err(|_| UNAVAILABLE)?;
            Some(registration["redirect_uris"].clone())
        } else {
            None
        };
        #[cfg(test)]
        {
            *request.request.uri_mut() =
                format!("{}{}", self.endpoint, request.request.uri().path())
                    .parse()
                    .unwrap();
        }
        request.redirect_policy = OAuthHttpRedirectPolicy::Stop;
        let response = self.client.execute(request).await.map_err(|error| {
            if error
                .downcast_ref::<reqwest_mcp::Error>()
                .is_some_and(reqwest_mcp::Error::is_timeout)
            {
                PresetError::Timeout
            } else {
                PresetError::ConnectionFailed
            }
        })?;
        let status = response.status();
        if status.is_redirection() {
            return Err(UNAVAILABLE);
        }
        let body: Value = serde_json::from_slice(response.body()).unwrap_or(Value::Null);
        if !status.is_success() || body.get("error").is_some() {
            return Err(match (status, body["error"].as_str()) {
                (StatusCode::REQUEST_TIMEOUT | StatusCode::GATEWAY_TIMEOUT, _) => {
                    PresetError::Timeout
                }
                (StatusCode::TOO_MANY_REQUESTS, _) => PresetError::ConnectionFailed,
                (status, _) if status.is_server_error() => PresetError::ConnectionFailed,
                (_, Some("server_error" | "temporarily_unavailable")) => {
                    PresetError::ConnectionFailed
                }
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
            });
        }
        if uri == RESOURCE_METADATA {
            let servers = body["authorization_servers"]
                .as_array()
                .ok_or(UNAVAILABLE)?;
            if body["resource"] != RESOURCE
                || servers.first().and_then(Value::as_str) != Some(ISSUER)
                || body.get("authorization_server").is_some()
                || servers
                    .iter()
                    .any(|url| url != ISSUER && url != "https://context7.com")
            {
                return Err(UNAVAILABLE);
            }
        }
        if let Some(redirect) = redirect
            && (body["redirect_uris"] != redirect
                || body
                    .get("token_endpoint_auth_method")
                    .is_some_and(|method| method != "none"))
        {
            return Err(UNAVAILABLE);
        }
        Ok(response)
    }
}

impl OAuthHttpClient for OAuthTransport {
    fn execute(&self, request: OAuthHttpRequest) -> OAuthHttpClientFuture<'_> {
        Box::pin(async move {
            self.send(request).await.map_err(|code| {
                let _ = self.failure.set(code);
                "Context7 authorization request failed".into()
            })
        })
    }
}

pub(super) struct Login {
    clock: crate::Clock,
    manager: AuthorizationManager,
    transport: Arc<OAuthTransport>,
    client_id: String,
    callback: callback::Listener,
    state: String,
    deadline: Instant,
}

impl McpPool {
    async fn context7_manager(
        &self,
    ) -> Result<(AuthorizationManager, Arc<OAuthTransport>), PresetError> {
        let transport = Arc::new(OAuthTransport {
            client: Box::new(default_oauth_http_client().map_err(|_| UNAVAILABLE)?),
            failure: OnceLock::new(),
            #[cfg(test)]
            endpoint: self
                .context7_endpoint
                .get()
                .expect("Context7 needs a local fixture")
                .clone(),
        });
        let manager = AuthorizationManager::new_with_oauth_http_client(RESOURCE, transport.clone())
            .await
            .map_err(|_| UNAVAILABLE)?;
        Ok((manager, transport))
    }

    pub(super) async fn refresh_context7(
        &self,
        credential: &Credential,
    ) -> Result<Credential, PresetError> {
        let Credential::Oauth {
            access_token,
            refresh_token: Some(refresh),
            client_id,
            issuer,
            scopes,
            ..
        } = credential
        else {
            return Err(PresetError::AuthExpired);
        };
        if issuer != ISSUER || !config::valid_server_name(client_id) {
            return Err(PresetError::AuthDenied);
        }
        let (mut manager, transport) = self.context7_manager().await?;
        let mut metadata = AuthorizationMetadata::default();
        metadata.issuer = Some(issuer.clone());
        metadata.authorization_endpoint = AUTHORIZE.into();
        metadata.token_endpoint = TOKEN.into();
        manager.set_metadata(metadata);
        manager
            .configure_client_id(client_id)
            .map_err(|_| UNAVAILABLE)?;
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
        oauth_credential(token, client_id.clone(), granted, self.now())
    }

    pub(super) async fn context7_login(&self) -> Result<(ConnectEvent, Login), PresetError> {
        let (mut manager, transport) = self.context7_manager().await?;
        let challenge = format!("Bearer resource_metadata=\"{RESOURCE_METADATA}\"");
        let resolution = manager
            .resolve_metadata_from_challenge(Some(&challenge))
            .await
            .map_err(|_| transport.error(UNAVAILABLE))?;
        let metadata = resolution.metadata;
        if !matches!(
            resolution.source,
            AuthorizationMetadataSource::ProtectedResourceMetadata
        ) || metadata.issuer.as_deref() != Some(ISSUER)
            || metadata.authorization_endpoint != AUTHORIZE
            || metadata.registration_endpoint.as_deref() != Some(REGISTER)
            || metadata.token_endpoint != TOKEN
            || !metadata
                .code_challenge_methods_supported
                .as_ref()
                .is_some_and(|methods| methods.iter().any(|method| method == "S256"))
            || !metadata
                .additional_fields
                .get("token_endpoint_auth_methods_supported")
                .and_then(Value::as_array)
                .is_some_and(|methods| methods.iter().any(|method| method == "none"))
        {
            return Err(UNAVAILABLE);
        }
        let mut scopes = vec!["profile", "email"];
        if metadata
            .scopes_supported
            .as_ref()
            .is_some_and(|list| list.iter().any(|scope| scope == "offline_access"))
        {
            scopes.push("offline_access");
        }
        manager.set_metadata(metadata);
        let callback = callback::Listener::bind().await?;
        let registration = manager
            .register_client("Holt", &callback.redirect_uri(), &scopes)
            .await
            .map_err(|_| transport.error(UNAVAILABLE))?;
        if registration.client_secret.is_some()
            || !config::valid_server_name(&registration.client_id)
        {
            return Err(UNAVAILABLE);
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
                client_id: registration.client_id,
                callback,
                state,
                deadline: Instant::now() + LIFETIME,
            },
        ))
    }
}

impl Login {
    pub(super) async fn exchange(self) -> Result<Credential, PresetError> {
        let code = timeout_at(self.deadline, self.callback.receive(&self.state))
            .await
            .map_err(|_| PresetError::AuthExpired)??;
        if Instant::now() >= self.deadline {
            return Err(PresetError::AuthExpired);
        }
        let token = self
            .manager
            .exchange_code_for_token_with_issuer(&code, &self.state, Some(ISSUER))
            .await
            .map_err(|_| self.transport.error(PresetError::AuthDenied))?;
        oauth_credential(
            token,
            self.client_id,
            self.manager.get_current_scopes().await,
            self.clock.now().timestamp().max(0) as u64,
        )
    }
}

fn oauth_credential(
    token: OAuthTokenResponse,
    client_id: String,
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
        issuer: ISSUER.into(),
        client_id,
        scopes,
    })
}
