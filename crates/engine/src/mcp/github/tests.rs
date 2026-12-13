use super::*;
use crate::tools::test_http::{self, Server, response};
use serde_json::json;
use std::sync::{Arc, Mutex};
use tempfile::tempdir;

fn challenge() -> Value {
    json!({
        "user_code":"ABCD-1234", "device_code":"PRIVATE_DEVICE",
        "verification_uri":"https://github.com/login/device",
        "interval":3, "expires_in":90, "extra":"PRIVATE_BODY"
    })
}

fn reply(body: Value) -> Vec<u8> {
    response("200 OK", "application/json", body.to_string().as_bytes())
}

async fn start(server: &Server) -> Result<(ConnectEvent, Device), PresetError> {
    let dir = tempdir().unwrap();
    let pool = McpPool::load(dir.path()).unwrap();
    pool.github_endpoint.set(server.base.clone()).unwrap();
    pool.github_device().await
}

async fn after_delay<F: Future>(future: F, seconds: u64) -> F::Output {
    tokio::pin!(future);
    tokio::time::pause();
    assert!(futures::poll!(&mut future).is_pending());
    tokio::time::advance(Duration::from_secs(seconds)).await;
    tokio::time::resume();
    future.await
}

#[tokio::test]
async fn polls_on_the_requested_schedule_and_slow_down_persists() {
    let times = Arc::new(Mutex::new(Vec::new()));
    let recorded = times.clone();
    let server = test_http::serve(move |path, _| {
        let mut times = recorded.lock().unwrap();
        times.push(Instant::now());
        match times.len() {
            1 => {
                assert_eq!(path, "/login/device/code");
                reply(challenge())
            }
            2 | 4 => reply(json!({"error":"authorization_pending"})),
            3 => reply(json!({"error":"slow_down"})),
            5 => {
                reply(json!({"access_token":"PRIVATE_TOKEN","token_type":"bearer","scope":"repo"}))
            }
            _ => panic!("unexpected poll"),
        }
    })
    .await;
    let (event, mut device) = start(&server).await.unwrap();
    let frame = serde_json::to_value(event).unwrap();
    let expires = frame["expiresAt"].as_u64().unwrap();
    assert!((89..=90).contains(&(expires - chrono::Utc::now().timestamp() as u64)));
    assert_eq!(
        frame,
        json!({
            "stage":"authorizing", "url":"https://github.com/login/device",
            "userCode":"ABCD-1234","expiresAt":expires
        })
    );
    for delay in [3, 3, 8] {
        assert_eq!(device.interval, delay);
        assert!(after_delay(device.poll(), delay).await.unwrap().is_none());
    }
    let credential = after_delay(device.exchange(), 8).await.unwrap();
    assert!(!format!("{credential:?}").contains("PRIVATE"));
    assert!(
        matches!(credential, Credential::Device { access_token, scopes, .. }
        if access_token == "PRIVATE_TOKEN" && scopes == ["repo"])
    );
    let times = times.lock().unwrap();
    let delays = times
        .windows(2)
        .map(|pair| (pair[1] - pair[0]).as_secs())
        .collect::<Vec<_>>();
    assert_eq!(delays, [3, 3, 8, 8]);
    for (index, head) in server.requests().iter().enumerate() {
        let path = if index == 0 {
            "/login/device/code"
        } else {
            "/login/oauth/access_token"
        };
        assert!(head.starts_with(&format!("POST {path} HTTP/1.1")));
        let headers = head.to_ascii_lowercase();
        assert!(headers.contains("accept: application/json"));
        assert!(headers.contains("content-type: application/x-www-form-urlencoded"));
        assert!(!headers.contains("authorization:"));
    }
    let bodies = server.bodies();
    assert_eq!(bodies[0], b"client_id=holt-test&scope=repo");
    for body in &bodies[1..] {
        assert_eq!(body, b"client_id=holt-test&device_code=PRIVATE_DEVICE&grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code");
    }
}

#[tokio::test]
async fn expiry_limits_the_wait_and_inflight_exchange() {
    for lifetime in [2, 5] {
        let arrived = Arc::new(tokio::sync::Notify::new());
        let notify = arrived.clone();
        let server = test_http::serve(move |path, _| {
            if path == "/login/device/code" {
                let mut body = challenge();
                body["expires_in"] = json!(lifetime);
                reply(body)
            } else {
                notify.notify_one();
                Vec::new()
            }
        })
        .await;
        let (_, device) = start(&server).await.unwrap();
        let exchange = device.exchange();
        tokio::pin!(exchange);
        if lifetime == 5 {
            tokio::select! {
                result = after_delay(&mut exchange, 3) => panic!("early exchange: {result:?}"),
                _ = arrived.notified() => {}
            }
        }
        tokio::time::pause();
        assert_eq!(exchange.await.unwrap_err(), PresetError::AuthExpired);
        tokio::time::resume();
        assert_eq!(server.requests().len(), if lifetime == 2 { 1 } else { 2 });
    }
}

#[tokio::test]
async fn rejects_untrusted_or_malformed_challenges_and_redirects() {
    for (key, value) in [
        (
            "verification_uri",
            json!("https://github.com/login/device?PRIVATE"),
        ),
        (
            "verification_uri",
            json!("https://github.com.example.org/login/device"),
        ),
        ("user_code", json!("PRIVATE_DEVICE")),
        ("device_code", json!("")),
        ("interval", json!(0)),
    ] {
        let mut body = challenge();
        body[key] = value;
        let server = test_http::serve(move |_, _| reply(body.clone())).await;
        assert_eq!(start(&server).await.err(), Some(FAILED));
        assert_eq!(server.requests().len(), 1);
    }
    let sink = test_http::serve(|_, _| reply(challenge())).await;
    let location = sink.base.clone();
    let server = test_http::serve(move |_, _| test_http::redirect(&location)).await;
    assert_eq!(start(&server).await.err(), Some(FAILED));
    let location = sink.base.clone();
    let server = test_http::serve(move |path, _| {
        if path == "/login/device/code" {
            reply(challenge())
        } else {
            test_http::redirect(&location)
        }
    })
    .await;
    let (_, device) = start(&server).await.unwrap();
    assert_eq!(after_delay(device.exchange(), 3).await.unwrap_err(), FAILED);
    assert!(sink.requests().is_empty());
}

#[tokio::test]
async fn unreachable_login_service_is_a_connection_failure() {
    let server = test_http::serve(|_, _| Vec::new()).await;
    let pool = McpPool::load(tempdir().unwrap().path()).unwrap();
    pool.github_endpoint.set(server.base.clone()).unwrap();
    drop(server);
    tokio::task::yield_now().await;
    assert_eq!(
        pool.github_device().await.err(),
        Some(PresetError::ConnectionFailed)
    );
}

#[tokio::test]
async fn exchange_errors_and_trace_logs_never_include_private_data() {
    let log = tempfile::tempfile().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(log.try_clone().unwrap())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    tracing::info!("capture-start");
    for (body, code) in [
        (json!({"error":"access_denied"}), PresetError::AuthDenied),
        (json!({"error":"expired_token"}), PresetError::AuthExpired),
        (
            json!({"error":"device_flow_disabled"}),
            PresetError::GithubAppUnavailable,
        ),
        (
            json!({"error":"organization_restricted"}),
            PresetError::OrganizationRestricted,
        ),
        (
            json!({"error":"insufficient_scope"}),
            PresetError::PermissionDenied,
        ),
        (
            json!({"access_token":"PRIVATE_TOKEN","token_type":"bearer","scope":"public_repo"}),
            PresetError::PermissionDenied,
        ),
        (json!({"error":"PRIVATE_UNKNOWN"}), FAILED),
    ] {
        let server = test_http::serve(move |path, _| {
            if path == "/login/device/code" {
                return reply(challenge());
            }
            let mut body = body.clone();
            body["error_description"] = json!("PRIVATE_BODY");
            reply(body)
        })
        .await;
        let (_, device) = start(&server).await.unwrap();
        assert_eq!(after_delay(device.exchange(), 3).await.unwrap_err(), code);
        assert_eq!(server.requests().len(), 2);
    }
    use std::io::{Read, Seek};
    let mut logs = String::new();
    let mut log = log;
    log.rewind().unwrap();
    log.read_to_string(&mut logs).unwrap();
    assert!(logs.contains("capture-start"));
    assert!(!logs.contains("PRIVATE"));
}
