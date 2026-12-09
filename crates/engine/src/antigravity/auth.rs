//! Instance authentication operations (tech-design §3.4, REQ-09/10/11).
//!
//! Verified against a real `agy` 1.5.26 during development: the runtime
//! declares exactly `oauth-personal`, `oauth-business`,
//! `gemini-api-key`, and `agent-platform` in `initialize`, and its
//! `authenticate` opens the browser itself and blocks on a loopback
//! callback (`http://localhost:<port>/auth/callback`). Holt therefore
//! never implements PKCE or touches OAuth tokens: it spawns the
//! runtime under the instance profile, calls `authenticate`, and waits.
//!
//! Operation lifecycle: `WaitingForBrowser` → `Success | Failed |
//! Cancelled`, with a hard timeout. A second start for an instance with
//! a live operation returns the same operation (idempotent clicks).
//! Cancellation closes the connection the operation owns; the instance
//! record is untouched, so a retry starts clean.
//!
//! Manual completion: when the browser cannot reach the loopback (odd
//! network setups), the user pastes the full callback URL the browser
//! landed on; [`AuthManager::submit_callback_url`] validates it is a
//! localhost `/auth/callback` URL and delivers it to the waiting
//! runtime exactly as a browser navigation would. A bare code carries
//! none of the callback's `state`, so it is rejected with that reason
//! rather than guessed at.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use holt_acp::{AcpConnection, ConnectOptions, InitializeOptions};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::profile;
use super::runtime::RuntimeLease;
use crate::agents::{AgentInstanceRecord, clear_api_key, reveal_api_key, store_api_key};

/// Default ceiling on one login operation before it fails as timed out.
pub const DEFAULT_OPERATION_TIMEOUT: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AuthState {
    WaitingForBrowser,
    Authenticating,
    Success,
    Failed,
    Cancelled,
}

impl AuthState {
    pub fn is_live(self) -> bool {
        matches!(
            self,
            AuthState::WaitingForBrowser | AuthState::Authenticating
        )
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthOperation {
    pub id: String,
    pub instance_id: String,
    /// Runtime-declared auth method id.
    pub method: String,
    pub state: AuthState,
    pub started_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    UnknownOperation(String),
    InvalidCallback(String),
    AlreadyRunning(String),
    NotConfigured(String),
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuthError::UnknownOperation(id) => write!(f, "unknown auth operation {id}"),
            AuthError::InvalidCallback(m) => write!(f, "invalid callback: {m}"),
            AuthError::AlreadyRunning(id) => write!(f, "auth operation {id} already running"),
            AuthError::NotConfigured(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for AuthError {}

struct LiveOperation {
    operation: AuthOperation,
    cancel: CancellationToken,
}

pub struct AuthManager {
    data_dir: PathBuf,
    credentials: crate::credentials::HoltCredentialStore,
    operations: Arc<Mutex<BTreeMap<String, LiveOperation>>>,
    timeout: Duration,
}

impl AuthManager {
    pub fn new(
        data_dir: impl Into<PathBuf>,
        credentials: crate::credentials::HoltCredentialStore,
    ) -> Self {
        Self {
            data_dir: data_dir.into(),
            credentials,
            operations: Arc::new(Mutex::new(BTreeMap::new())),
            timeout: DEFAULT_OPERATION_TIMEOUT,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn operation(&self, id: &str) -> Option<AuthOperation> {
        self.operations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .map(|live| live.operation.clone())
    }

    /// The live operation for an instance, if one is running.
    pub fn running_for(&self, instance_id: &str) -> Option<AuthOperation> {
        self.operations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .find(|live| {
                live.operation.instance_id == instance_id && live.operation.state.is_live()
            })
            .map(|live| live.operation.clone())
    }

    fn set_state(&self, id: &str, state: AuthState, error: Option<String>) {
        if let Ok(mut ops) = self.operations.lock()
            && let Some(live) = ops.get_mut(id)
        {
            live.operation.state = state;
            live.operation.error = error;
        }
    }

    /// Starts a login for `instance` on its already-selected `lease`.
    ///
    /// - OAuth methods: spawns the runtime in the instance profile and
    ///   awaits `authenticate(method)`; the runtime drives the browser.
    /// - `gemini-api-key`: requires `api_key`; the key is verified by a
    ///   probe session and only then stored in the credential store.
    ///
    /// Idempotent: a live operation for the same instance is returned
    /// instead of starting a second browser flow.
    pub async fn start_login(
        &self,
        instance: &AgentInstanceRecord,
        lease: RuntimeLease,
        api_key: Option<String>,
    ) -> Result<AuthOperation, AuthError> {
        if let Some(running) = self.running_for(&instance.id) {
            return Ok(running);
        }
        let base_env = ambient_base_env();
        let profile_dir = profile::prepare_profile(&self.data_dir, instance)
            .map_err(|e| AuthError::NotConfigured(e.to_string()))?;
        let env = profile::child_env(&self.data_dir, instance, api_key.as_deref(), &base_env);

        let operation = AuthOperation {
            id: uuid::Uuid::new_v4().to_string(),
            instance_id: instance.id.clone(),
            method: instance.auth.method.clone(),
            state: if instance.auth.method == "gemini-api-key" {
                AuthState::Authenticating
            } else {
                AuthState::WaitingForBrowser
            },
            started_at: chrono::Utc::now().timestamp(),
            error: None,
        };
        let cancel = CancellationToken::new();
        let handle = Arc::new(self.clone_parts());
        let id = operation.id.clone();
        self.operations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                id.clone(),
                LiveOperation {
                    operation: operation.clone(),
                    cancel: cancel.clone(),
                },
            );

        let instance = instance.clone();
        let timeout = self.timeout;
        let task_id = id.clone();
        tokio::spawn(async move {
            let _ = run_login(
                handle,
                task_id,
                instance,
                lease,
                env,
                profile_dir,
                api_key,
                cancel.clone(),
                timeout,
            )
            .await;
        });
        Ok(operation)
    }

    fn clone_parts(&self) -> AuthManagerParts {
        AuthManagerParts {
            credentials: self.credentials.clone(),
            operations: self.operations.clone(),
        }
    }

    /// Cancels a live operation: its connection closes, the instance
    /// stays unconfigured, and a retry may start clean. Unknown or
    /// finished operations are an error the caller can ignore.
    pub fn cancel(&self, operation_id: &str) -> Result<(), AuthError> {
        let cancel = {
            let ops = self.operations.lock().unwrap_or_else(|e| e.into_inner());
            let live = ops
                .get(operation_id)
                .ok_or_else(|| AuthError::UnknownOperation(operation_id.to_string()))?;
            if !live.operation.state.is_live() {
                return Err(AuthError::AlreadyRunning(operation_id.to_string()));
            }
            live.cancel.clone()
        };
        cancel.cancel();
        self.set_state(operation_id, AuthState::Cancelled, None);
        Ok(())
    }

    /// Delivers a user-pasted callback URL to the waiting runtime.
    /// Only a loopback `/auth/callback` URL is accepted — anything else
    /// (including a bare code with no `state`) is rejected untouched.
    pub async fn submit_callback_url(
        &self,
        operation_id: &str,
        input: &str,
    ) -> Result<(), AuthError> {
        let running = self
            .operation(operation_id)
            .filter(|op| op.state.is_live())
            .ok_or_else(|| AuthError::UnknownOperation(operation_id.to_string()))?;
        let _ = running;
        let url = validate_callback_url(input)?;
        // Deliver exactly as a browser navigation would: the runtime's
        // loopback handler receives the code and completes the exchange.
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| AuthError::InvalidCallback(e.to_string()))?;
        client
            .get(url.as_str())
            .send()
            .await
            .map_err(|e| AuthError::InvalidCallback(format!("callback delivery failed: {e}")))?;
        Ok(())
    }

    /// Whether `instance` currently authenticates against its runtime:
    /// a probe connection that can open a session in the profile.
    /// `gemini-api-key` instances probe with the stored key.
    pub async fn check_authenticated(
        &self,
        instance: &AgentInstanceRecord,
        lease: &RuntimeLease,
    ) -> Result<bool, String> {
        let profile_dir = profile::instance_profile_dir(&self.data_dir, &instance.id);
        let stored_key = reveal_api_key(&self.credentials, &instance.id).await;
        let env = profile::child_env(
            &self.data_dir,
            instance,
            stored_key.as_deref(),
            &ambient_base_env(),
        );
        Ok(verify_session(lease, &env, &profile_dir).await.is_ok())
    }

    /// Ends the runtime-side login for this profile (`logout`), then
    /// clears the stored API key. The caller stops the instance's live
    /// sessions first and decides about the profile directory itself
    /// (REQ-12): this function only ends the authenticated session —
    /// a `gemini-api-key` instance has no runtime session to end, so
    /// clearing its stored key is the whole sign-out.
    pub async fn logout(
        &self,
        instance: &AgentInstanceRecord,
        lease: &RuntimeLease,
    ) -> Result<(), String> {
        let profile_dir = profile::instance_profile_dir(&self.data_dir, &instance.id);
        let stored_key = reveal_api_key(&self.credentials, &instance.id).await;
        let env = profile::child_env(
            &self.data_dir,
            instance,
            stored_key.as_deref(),
            &ambient_base_env(),
        );
        if instance.auth.method != "gemini-api-key" {
            with_connection(lease, &env, &profile_dir, |connection| {
                Box::pin(async move { connection.logout().await.map_err(|e| e.to_string()) })
            })
            .await?;
        }
        // Clear any stored key (no-op for OAuth instances).
        clear_api_key(&self.credentials, &instance.id)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}

#[derive(Clone)]
struct AuthManagerParts {
    credentials: crate::credentials::HoltCredentialStore,
    operations: Arc<Mutex<BTreeMap<String, LiveOperation>>>,
}

impl AuthManagerParts {
    fn set_state(&self, id: &str, state: AuthState, error: Option<String>) {
        if let Ok(mut ops) = self.operations.lock()
            && let Some(live) = ops.get_mut(id)
            && live.operation.state.is_live()
        {
            live.operation.state = state;
            live.operation.error = error;
        }
    }
}

fn ambient_base_env() -> BTreeMap<String, String> {
    std::env::vars().collect()
}

fn connect_options(
    lease: &RuntimeLease,
    env: &BTreeMap<String, String>,
    profile_dir: &Path,
    cwd: &Path,
) -> ConnectOptions {
    ConnectOptions::new(lease.path.clone(), cwd.to_path_buf())
        .args(profile::acp_args(profile_dir))
        .env(super::runtime::RuntimeLease::child_env(env.clone()))
        .startup_timeout(Duration::from_secs(20))
}

async fn with_connection<F, Fut>(
    lease: &RuntimeLease,
    env: &BTreeMap<String, String>,
    profile_dir: &Path,
    f: F,
) -> Result<(), String>
where
    F: FnOnce(Arc<AcpConnection>) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let mut connection = AcpConnection::connect(
        connect_options(lease, env, profile_dir, profile_dir),
        Arc::new(holt_acp::permissions::DenyAllHandler),
    )
    .await
    .map_err(|e| e.to_string())?;
    connection
        .initialize(&InitializeOptions::default())
        .await
        .map_err(|e| e.to_string())?;
    let shared = Arc::new(connection);
    let result = f(shared.clone()).await;
    // AcpConnection is not Sync-movable out of the Arc after use; shut
    // the driver down via the shared close signal and drop our handle.
    shared.request_close();
    result
}

/// Opens a throwaway session in the profile: success proves the
/// instance's current credentials authenticate (used for API-key
/// verification and `check_authenticated`).
async fn verify_session(
    lease: &RuntimeLease,
    env: &BTreeMap<String, String>,
    profile_dir: &Path,
) -> Result<(), String> {
    let mut connection = AcpConnection::connect(
        connect_options(lease, env, profile_dir, profile_dir),
        Arc::new(holt_acp::permissions::DenyAllHandler),
    )
    .await
    .map_err(|e| e.to_string())?;
    connection
        .initialize(&InitializeOptions::default())
        .await
        .map_err(|e| e.to_string())?;
    let session = connection
        .session_new(holt_acp::SessionConfig {
            cwd: profile_dir.to_path_buf(),
            ..Default::default()
        })
        .await
        .map_err(|e| e.to_string())?;
    let _ = connection.session_close(&session.session_id).await;
    connection.shutdown().await;
    Ok(())
}

/// The spawned login task body. Owns the operation's connection; every
/// exit path writes a terminal state unless `cancel` already did.
#[allow(clippy::too_many_arguments)]
async fn run_login(
    parts: Arc<AuthManagerParts>,
    operation_id: String,
    instance: AgentInstanceRecord,
    lease: RuntimeLease,
    env: BTreeMap<String, String>,
    profile_dir: PathBuf,
    api_key: Option<String>,
    cancel: CancellationToken,
    timeout: Duration,
) -> Result<(), String> {
    let finish = |parts: &AuthManagerParts, state: AuthState, error: Option<String>| {
        parts.set_state(&operation_id, state, error);
    };

    if instance.auth.method == "gemini-api-key" {
        let Some(key) = api_key.filter(|k| !k.trim().is_empty()) else {
            finish(
                &parts,
                AuthState::Failed,
                Some("a Gemini API key is required".into()),
            );
            return Ok(());
        };
        let work = async {
            verify_session(&lease, &env, &profile_dir).await?;
            store_api_key(&parts.credentials, &instance.id, &key)
                .await
                .map_err(|e| e.to_string())?;
            Ok::<(), String>(())
        };
        return finish_from(&parts, &operation_id, &cancel, timeout, work).await;
    }

    // OAuth-family: the runtime opens the browser and blocks in
    // `authenticate` on its loopback callback.
    let mut connection = match AcpConnection::connect(
        connect_options(&lease, &env, &profile_dir, &profile_dir),
        Arc::new(holt_acp::permissions::DenyAllHandler),
    )
    .await
    {
        Ok(connection) => connection,
        Err(error) => {
            finish(&parts, AuthState::Failed, Some(error.to_string()));
            return Ok(());
        }
    };
    if let Err(error) = connection.initialize(&InitializeOptions::default()).await {
        connection.request_close();
        finish(&parts, AuthState::Failed, Some(error.to_string()));
        return Ok(());
    }
    // Declared-method check: never call authenticate with an id the
    // runtime did not offer in this very initialize (REQ-09).
    let declared: Vec<String> = connection
        .identity()
        .map(|identity| {
            identity
                .auth_methods
                .iter()
                .map(|m| m.id().to_string())
                .collect()
        })
        .unwrap_or_default();
    if !declared.iter().any(|id| id == &instance.auth.method) {
        connection.request_close();
        finish(
            &parts,
            AuthState::Failed,
            Some(format!(
                "runtime does not offer auth method {} (offers: {})",
                instance.auth.method,
                declared.join(", ")
            )),
        );
        return Ok(());
    }

    let work = async {
        connection
            .authenticate(&instance.auth.method)
            .await
            .map_err(|e| e.to_string())?;
        Ok::<(), String>(())
    };
    finish_from(&parts, &operation_id, &cancel, timeout, work).await?;
    connection.request_close();
    Ok(())
}

/// Awaits `work` against cancellation and the operation timeout,
/// writing the terminal state. Cancellation closes the connection the
/// caller also holds, so the work future resolves as closed — the
/// Cancelled state written by `cancel()` wins because `set_state`
/// refuses to overwrite a terminal state.
async fn finish_from<Fut>(
    parts: &AuthManagerParts,
    operation_id: &str,
    cancel: &CancellationToken,
    timeout: Duration,
    work: Fut,
) -> Result<(), String>
where
    Fut: std::future::Future<Output = Result<(), String>>,
{
    tokio::select! {
        result = work => {
            match result {
                Ok(()) => parts.set_state(operation_id, AuthState::Success, None),
                Err(reason) => {
                    if cancel.is_cancelled() {
                        parts.set_state(operation_id, AuthState::Cancelled, None);
                    } else {
                        parts.set_state(operation_id, AuthState::Failed, Some(reason));
                    }
                }
            }
            Ok(())
        }
        _ = cancel.cancelled() => {
            parts.set_state(operation_id, AuthState::Cancelled, None);
            Ok(())
        }
        _ = tokio::time::sleep(timeout) => {
            parts.set_state(
                operation_id,
                AuthState::Failed,
                Some(format!("login timed out after {timeout:?}")),
            );
            Ok(())
        }
    }
}

/// Validates a pasted callback URL: http(s) loopback host, path ending
/// `/auth/callback`, and a `code`+`state` query pair. Returns the
/// parsed URL for delivery.
fn validate_callback_url(input: &str) -> Result<reqwest::Url, AuthError> {
    let trimmed = input.trim();
    let url = reqwest::Url::parse(trimmed).map_err(|_| {
        AuthError::InvalidCallback(
            "paste the full callback URL from the browser address bar (a bare code has no state and cannot complete login)"
                .into(),
        )
    })?;
    let host = url.host_str().unwrap_or_default();
    if !matches!(host, "localhost" | "127.0.0.1" | "::1") {
        return Err(AuthError::InvalidCallback(format!(
            "callback host {host} is not loopback"
        )));
    }
    if !url.path().ends_with("/auth/callback") {
        return Err(AuthError::InvalidCallback(format!(
            "callback path {} is not /auth/callback",
            url.path()
        )));
    }
    let has = |key: &str| url.query_pairs().any(|(k, v)| k == key && !v.is_empty());
    if !has("code") || !has("state") {
        return Err(AuthError::InvalidCallback(
            "callback URL is missing code/state parameters".into(),
        ));
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::{AgentKind, AuthConfig, ModelCache};

    #[test]
    fn callback_url_validation_is_strict() {
        assert!(
            validate_callback_url("http://localhost:62515/auth/callback?code=abc&state=xyz")
                .is_ok()
        );
        assert!(validate_callback_url("http://127.0.0.1:9/auth/callback?code=a&state=b").is_ok());
        // Bare code: rejected with the actionable reason.
        let err = validate_callback_url("4/0AfJohXn123").unwrap_err();
        assert!(err.to_string().contains("state"), "{err}");
        // Off-loopback and wrong path are refused.
        assert!(
            validate_callback_url("https://evil.example/auth/callback?code=a&state=b").is_err()
        );
        assert!(validate_callback_url("http://localhost:9/other?code=a&state=b").is_err());
        assert!(validate_callback_url("http://localhost:9/auth/callback?code=a").is_err());
        assert!(validate_callback_url("").is_err());
    }

    #[test]
    fn duplicate_start_returns_the_running_operation() {
        // Pure state-machine check without spawning: seed a live op and
        // confirm running_for finds it (start_login's idempotency path).
        let dir = tempfile::tempdir().unwrap();
        let credentials = crate::credentials::HoltCredentialStore::load(dir.path()).unwrap();
        let manager = AuthManager::new(dir.path(), credentials);
        let op = AuthOperation {
            id: "op-1".into(),
            instance_id: "inst".into(),
            method: "oauth-personal".into(),
            state: AuthState::WaitingForBrowser,
            started_at: 0,
            error: None,
        };
        manager.operations.lock().unwrap().insert(
            op.id.clone(),
            LiveOperation {
                operation: op,
                cancel: CancellationToken::new(),
            },
        );
        assert_eq!(manager.running_for("inst").unwrap().id, "op-1");
        manager.cancel("op-1").unwrap();
        assert_eq!(
            manager.operation("op-1").unwrap().state,
            AuthState::Cancelled
        );
        assert!(manager.running_for("inst").is_none());
        assert!(
            manager.cancel("op-1").is_err(),
            "finished ops cannot cancel again"
        );
        assert!(manager.cancel("missing").is_err());
    }
}

#[cfg(test)]
mod fake_agent_tests {
    use super::*;
    use std::io::{Read as _, Write as _};
    use std::time::Instant;

    const FAKE_AGY: &str = r##"
import json, os, sys

MODE = "__FAKE_MODE__"
SESSION_MODE = "__FAKE_SESSION_MODE__"
LOG = "__FAKE_LOG__"

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n"); sys.stdout.flush()

def log(line):
    if LOG:
        with open(LOG, "a") as f: f.write(line + "\n")

while True:
    line = sys.stdin.readline()
    if not line: sys.exit(0)
    msg = json.loads(line)
    method = msg.get("method"); mid = msg.get("id")
    log(str(method))
    if method == "initialize":
        send({"jsonrpc":"2.0","id":mid,"result":{
            "protocolVersion":1,
            "agentCapabilities":{"loadSession":True},
            "authMethods":[{"id":"oauth-personal","name":"Google"},{"id":"oauth-business","name":"Enterprise"},{"id":"gemini-api-key","name":"API key"},{"id":"agent-platform","name":"Platform"}],
            "agentInfo":{"name":"fake-agy","version":"1.5.27"}}})
    elif method == "authenticate":
        if MODE == "hang":
            continue
        if MODE == "fail":
            send({"jsonrpc":"2.0","id":mid,"error":{"code":-32000,"message":"user denied"}})
        else:
            send({"jsonrpc":"2.0","id":mid,"result":{}})
    elif method == "session/new":
        if SESSION_MODE == "fail":
            send({"jsonrpc":"2.0","id":mid,"error":{"code":-32000,"message":"invalid api key"}})
        else:
            send({"jsonrpc":"2.0","id":mid,"result":{"sessionId":"probe-session","configOptions":[]}})
    elif method == "logout":
        send({"jsonrpc":"2.0","id":mid,"result":{}})
    elif mid is not None:
        send({"jsonrpc":"2.0","id":mid,"result":{}})
"##;

    fn instance(id: &str, method: &str) -> crate::agents::AgentInstanceRecord {
        crate::agents::AgentInstanceRecord {
            id: id.into(),
            kind: crate::agents::AgentKind::Antigravity,
            name: id.into(),
            enabled: true,
            auth: crate::agents::AuthConfig {
                method: method.into(),
                project: None,
                location: None,
            },
            binary_path_override: None,
            model_cache: Default::default(),
            created_at: 0,
            updated_at: 0,
        }
    }

    fn write_fake(dir: &Path) -> PathBuf {
        write_fake_mode(dir, "ok", "ok", "")
    }

    fn write_fake_mode(dir: &Path, mode: &str, session_mode: &str, log: &str) -> PathBuf {
        let script = dir.join("agy");
        let body = FAKE_AGY
            .replace("__FAKE_MODE__", mode)
            .replace("__FAKE_SESSION_MODE__", session_mode)
            .replace("__FAKE_LOG__", log);
        std::fs::write(&script, format!("#!/usr/bin/env python3\n{body}")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        script
    }

    async fn wait_state(
        manager: &AuthManager,
        id: &str,
        want: impl Fn(AuthState) -> bool,
    ) -> AuthOperation {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let op = manager.operation(id).expect("operation exists");
            if want(op.state) {
                return op;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for state, at {op:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn setup(dir: &Path) -> (AuthManager, RuntimeLease) {
        let credentials = crate::credentials::HoltCredentialStore::load(dir).unwrap();
        let manager = AuthManager::new(dir, credentials);
        let lease = RuntimeLease::for_test(write_fake(dir));
        (manager, lease)
    }

    #[tokio::test]
    async fn oauth_login_succeeds_and_is_idempotent_while_running() {
        let dir = tempfile::tempdir().unwrap();
        let (manager, lease) = setup(dir.path());
        let inst = super::super::super::agents::AgentInstanceRecord {
            id: "oauth-1".into(),
            ..instance("oauth-1", "oauth-personal")
        };
        let op = manager
            .start_login(&inst, lease.clone(), None)
            .await
            .unwrap();
        let again = manager
            .start_login(&inst, lease.clone(), None)
            .await
            .unwrap();
        assert_eq!(
            again.id, op.id,
            "duplicate start returns the running operation"
        );
        let done = wait_state(&manager, &op.id, |s| s == AuthState::Success).await;
        assert_eq!(done.state, AuthState::Success);
    }

    #[tokio::test]
    async fn hanging_authenticate_times_out_and_cancels() {
        let dir = tempfile::tempdir().unwrap();
        let credentials = crate::credentials::HoltCredentialStore::load(dir.path()).unwrap();
        let manager =
            AuthManager::new(dir.path(), credentials).with_timeout(Duration::from_millis(400));
        let lease = RuntimeLease::for_test(write_fake_mode(dir.path(), "hang", "ok", ""));
        let inst = instance("oauth-2", "oauth-personal");
        let op = manager
            .start_login(&inst, lease.clone(), None)
            .await
            .unwrap();
        let failed = wait_state(&manager, &op.id, |s| s == AuthState::Failed).await;
        assert!(failed.error.unwrap().contains("timed out"));

        // Cancel path on a fresh hanging operation.
        let op = manager
            .start_login(&inst, lease.clone(), None)
            .await
            .unwrap();
        manager.cancel(&op.id).unwrap();
        let cancelled = wait_state(&manager, &op.id, |s| s == AuthState::Cancelled).await;
        assert_eq!(cancelled.state, AuthState::Cancelled);
    }

    #[tokio::test]
    async fn api_key_login_verifies_then_stores() {
        let dir = tempfile::tempdir().unwrap();

        let (manager, lease) = setup(dir.path());
        let inst = instance("keyed", "gemini-api-key");
        let op = manager
            .start_login(&inst, lease, Some("AIza-test-key".into()))
            .await
            .unwrap();
        wait_state(&manager, &op.id, |s| s == AuthState::Success).await;
        assert_eq!(
            reveal_api_key(&manager.credentials, "keyed")
                .await
                .as_deref(),
            Some("AIza-test-key")
        );
        // And check_authenticated probes true with the stored key.
        let lease = RuntimeLease::for_test(write_fake(dir.path()));
        assert!(manager.check_authenticated(&inst, &lease).await.unwrap());
    }

    #[tokio::test]
    async fn invalid_api_key_is_not_stored() {
        let dir = tempfile::tempdir().unwrap();
        let credentials = crate::credentials::HoltCredentialStore::load(dir.path()).unwrap();
        let manager = AuthManager::new(dir.path(), credentials);
        let lease = RuntimeLease::for_test(write_fake_mode(dir.path(), "ok", "fail", ""));
        let inst = instance("badkey", "gemini-api-key");
        let op = manager
            .start_login(&inst, lease, Some("AIza-wrong".into()))
            .await
            .unwrap();
        let failed = wait_state(&manager, &op.id, |s| s == AuthState::Failed).await;
        assert!(failed.error.unwrap().contains("invalid api key"));
        assert!(
            reveal_api_key(&manager.credentials, "badkey")
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn callback_url_is_delivered_to_loopback_only() {
        let dir = tempfile::tempdir().unwrap();
        let credentials = crate::credentials::HoltCredentialStore::load(dir.path()).unwrap();
        let manager = AuthManager::new(dir.path(), credentials);
        let lease = RuntimeLease::for_test(write_fake_mode(dir.path(), "hang", "ok", ""));
        let inst = instance("oauth-3", "oauth-personal");
        let op = manager.start_login(&inst, lease, None).await.unwrap();

        // A stand-in loopback listener records the delivered request.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(String::new()));
        let seen_thread = seen.clone();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                if let Ok(n) = stream.read(&mut buf) {
                    *seen_thread.lock().unwrap() = String::from_utf8_lossy(&buf[..n]).into_owned();
                }
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
            }
        });

        manager
            .submit_callback_url(
                &op.id,
                &format!("http://127.0.0.1:{port}/auth/callback?code=abc&state=s1"),
            )
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            seen.lock()
                .unwrap()
                .contains("GET /auth/callback?code=abc&state=s1"),
            "loopback received the pasted callback"
        );
        // Invalid submissions are rejected without touching the operation.
        assert!(
            manager
                .submit_callback_url(&op.id, "bare-code")
                .await
                .is_err()
        );
        assert!(
            manager
                .submit_callback_url(&op.id, "https://evil.example/auth/callback?code=a&state=b")
                .await
                .is_err()
        );
        manager.cancel(&op.id).unwrap();
    }

    #[tokio::test]
    async fn logout_ends_runtime_session_and_clears_key() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("methods.log");
        let credentials = crate::credentials::HoltCredentialStore::load(dir.path()).unwrap();
        let manager = AuthManager::new(dir.path(), credentials);
        let lease = RuntimeLease::for_test(write_fake_mode(
            dir.path(),
            "ok",
            "ok",
            log.to_str().unwrap(),
        ));
        let inst = instance("keyed-out", "gemini-api-key");
        store_api_key(&manager.credentials, "keyed-out", "AIza-x")
            .await
            .unwrap();
        manager.logout(&inst, &lease).await.unwrap();
        assert!(
            reveal_api_key(&manager.credentials, "keyed-out")
                .await
                .is_none(),
            "stored key cleared on sign-out"
        );
    }
}
