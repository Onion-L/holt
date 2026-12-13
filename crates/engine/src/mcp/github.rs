use std::time::Duration;

use holt_rpc::mcp::{ConnectEvent, PresetError};
use reqwest::{Client, StatusCode, header::ACCEPT};
use serde_json::Value;
use tokio::time::{Instant, sleep, timeout_at};

use super::{
    McpPool, config,
    presets::{Credential, valid_secret},
};

const VERIFY: &str = "https://github.com/login/device";
const GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
const MAX_LIFETIME_SECS: u64 = 900;
const FAILED: PresetError = PresetError::ConnectionFailed;

fn github_scope() -> Result<&'static str, PresetError> {
    super::presets::find("github")
        .and_then(|preset| preset.auth)
        .and_then(|auth| auth.scopes.first().copied())
        .ok_or(FAILED)
}

pub(super) struct Device {
    clock: crate::Clock,
    http: Client,
    client_id: &'static str,
    scope: &'static str,
    token_url: String,
    device_code: String,
    interval: u64,
    deadline: Instant,
}

impl McpPool {
    pub(super) async fn github_device(&self) -> Result<(ConnectEvent, Device), PresetError> {
        #[cfg(not(test))]
        let (base, client_id) = (
            "https://github.com",
            option_env!("HOLT_GITHUB_OAUTH_CLIENT_ID"),
        );
        #[cfg(test)]
        let (base, client_id) = match self.github_endpoint.get() {
            Some(endpoint) => (endpoint.as_str(), Some("holt-test")),
            None => ("", None),
        };
        let client_id = client_id
            .map(str::trim)
            .filter(|id| valid_secret(id))
            .ok_or(PresetError::GithubAppUnavailable)?;
        let http = Client::builder()
            .user_agent(concat!("Holt/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_millis(config::DEFAULT_STARTUP_TIMEOUT_MS))
            .build()
            .map_err(|_| FAILED)?;
        let scope = github_scope()?;
        let body = post(
            &http,
            &format!("{base}/login/device/code"),
            &[("client_id", client_id), ("scope", scope)],
        )
        .await?;
        if let Some(error) = body["error"].as_str() {
            return Err(auth_error(error));
        }
        let user_code = body["user_code"].as_str().ok_or(FAILED)?;
        let device_code = body["device_code"]
            .as_str()
            .filter(|code| valid_secret(code))
            .ok_or(FAILED)?;
        if body["verification_uri"] != VERIFY
            || !valid_user_code(user_code)
            || user_code == device_code
        {
            return Err(FAILED);
        }
        let lifetime = body["expires_in"]
            .as_u64()
            .ok_or(FAILED)?
            .min(MAX_LIFETIME_SECS);
        if lifetime == 0 {
            return Err(PresetError::AuthExpired);
        }
        let interval = body["interval"]
            .as_u64()
            .filter(|value| *value > 0)
            .ok_or(FAILED)?;
        let event = ConnectEvent::Authorizing {
            url: VERIFY.into(),
            user_code: Some(user_code.into()),
            expires_at: self.now() + lifetime,
        };
        Ok((
            event,
            Device {
                clock: self.clock.clone(),
                http,
                client_id,
                scope,
                token_url: format!("{base}/login/oauth/access_token"),
                device_code: device_code.into(),
                interval,
                deadline: Instant::now() + Duration::from_secs(lifetime),
            },
        ))
    }
}

impl Device {
    pub(super) async fn exchange(mut self) -> Result<Credential, PresetError> {
        timeout_at(self.deadline, async {
            loop {
                if let Some(credential) = self.poll().await? {
                    return Ok(credential);
                }
            }
        })
        .await
        .map_err(|_| PresetError::AuthExpired)?
    }

    async fn poll(&mut self) -> Result<Option<Credential>, PresetError> {
        sleep(Duration::from_secs(self.interval.min(MAX_LIFETIME_SECS))).await;
        if Instant::now() >= self.deadline {
            return Err(PresetError::AuthExpired);
        }
        let body = post(
            &self.http,
            &self.token_url,
            &[
                ("client_id", self.client_id),
                ("device_code", self.device_code.as_str()),
                ("grant_type", GRANT),
            ],
        )
        .await?;
        if Instant::now() >= self.deadline {
            return Err(PresetError::AuthExpired);
        }
        match body["error"].as_str() {
            Some("authorization_pending") => Ok(None),
            Some("slow_down") => {
                self.interval = self
                    .interval
                    .saturating_add(5)
                    .max(body["interval"].as_u64().unwrap_or_default());
                Ok(None)
            }
            Some(error) => Err(auth_error(error)),
            None => {
                let token = body["access_token"]
                    .as_str()
                    .filter(|value| valid_secret(value))
                    .ok_or(FAILED)?;
                if !body["token_type"]
                    .as_str()
                    .is_some_and(|kind| kind.eq_ignore_ascii_case("bearer"))
                {
                    return Err(FAILED);
                }
                if body["scope"] != self.scope {
                    return Err(PresetError::PermissionDenied);
                }
                let expires_at = body
                    .get("expires_in")
                    .map(|ttl| {
                        let now = self.clock.now().timestamp().max(0) as u64;
                        now.checked_add(ttl.as_u64().ok_or(FAILED)?)
                            .filter(|expiry| *expiry > now)
                            .ok_or(PresetError::AuthExpired)
                    })
                    .transpose()?;
                Ok(Some(Credential::Device {
                    expires_at,
                    access_token: token.into(),
                    scopes: vec![self.scope.into()],
                }))
            }
        }
    }
}

fn valid_user_code(code: &str) -> bool {
    code.len() == 9
        && code.bytes().enumerate().all(|(index, byte)| {
            if index == 4 {
                byte == b'-'
            } else {
                byte.is_ascii_uppercase() || byte.is_ascii_digit()
            }
        })
}

fn auth_error(error: &str) -> PresetError {
    match error {
        "access_denied" => PresetError::AuthDenied,
        "expired_token" | "incorrect_device_code" => PresetError::AuthExpired,
        "device_flow_disabled" | "incorrect_client_credentials" => {
            PresetError::GithubAppUnavailable
        }
        "insufficient_scope" | "invalid_scope" => PresetError::PermissionDenied,
        _ if organization_restricted(error) => PresetError::OrganizationRestricted,
        _ => FAILED,
    }
}

pub(super) fn organization_restricted(detail: &str) -> bool {
    let detail = detail.to_ascii_lowercase();
    [
        "organization_restricted",
        "organization_policy",
        "organization policy",
        "oauth app access restrictions",
        "saml enforcement",
    ]
    .iter()
    .any(|marker| detail.contains(marker))
}

fn network_error(error: reqwest::Error) -> PresetError {
    if error.is_timeout() {
        PresetError::Timeout
    } else {
        FAILED
    }
}

async fn post(http: &Client, url: &str, fields: &[(&str, &str)]) -> Result<Value, PresetError> {
    let mut response = http
        .post(url)
        .header(ACCEPT, "application/json")
        .form(fields)
        .send()
        .await
        .map_err(network_error)?;
    let status = response.status();
    if !matches!(
        status,
        StatusCode::OK | StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN
    ) {
        return Err(match status {
            StatusCode::UNAUTHORIZED => PresetError::AuthDenied,
            StatusCode::REQUEST_TIMEOUT | StatusCode::GATEWAY_TIMEOUT => PresetError::Timeout,
            _ => FAILED,
        });
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(network_error)? {
        if bytes.len() + chunk.len() > 16 * 1024 {
            return Err(FAILED);
        }
        bytes.extend_from_slice(&chunk);
    }
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if status == StatusCode::FORBIDDEN {
        if response.headers().contains_key("x-github-sso")
            || ["error", "message", "error_description"]
                .iter()
                .any(|key| body[key].as_str().is_some_and(organization_restricted))
        {
            return Err(PresetError::OrganizationRestricted);
        }
        return Err(PresetError::PermissionDenied);
    }
    if !body.is_object() || (!status.is_success() && !body["error"].is_string()) {
        return Err(FAILED);
    }
    Ok(body)
}

#[cfg(test)]
mod tests;
