use super::*;
use crate::{
    mcp::{
        preset_connect::tests::{answer, engine, events, installed, page, subscribe},
        presets::{self, CONTEXT7_ISSUER as ISSUER, CONTEXT7_RESOURCE as RESOURCE},
    },
    tools::test_http::{self, Server, response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use holt_rpc::{RpcClient, RpcSubscription, memory_client};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{collections::HashMap, fs, net::SocketAddr, path::Path};
use tempfile::tempdir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

const PRM: &str = "/.well-known/oauth-protected-resource/mcp/oauth";
const ASM: &str = "/.well-known/oauth-authorization-server";
const OIDC: &str = "/.well-known/openid-configuration";
const REG: &str = "/oauth/register";
const AUTHORIZE: &str = "https://clerk.context7.com/oauth/authorize";
const REGISTER: &str = "https://clerk.context7.com/oauth/register";
const TOKEN: &str = "https://clerk.context7.com/oauth/token";
const EXCHANGE: &str = "/oauth/token";
const PROBE: &str = "/mcp/oauth";

// Snapshots in fixtures/oauth/<id>/{prm,as}.json were fetched on 2026-12-14.
const OAUTH_FIXTURES: &[(&str, &str, &str)] = &[
    (
        "context7",
        include_str!("../fixtures/oauth/context7/prm.json"),
        include_str!("../fixtures/oauth/context7/as.json"),
    ),
    (
        "postman",
        include_str!("../fixtures/oauth/postman/prm.json"),
        include_str!("../fixtures/oauth/postman/as.json"),
    ),
    (
        "hugging-face",
        include_str!("../fixtures/oauth/hugging-face/prm.json"),
        include_str!("../fixtures/oauth/hugging-face/as.json"),
    ),
    (
        "firecrawl",
        include_str!("../fixtures/oauth/firecrawl/prm.json"),
        include_str!("../fixtures/oauth/firecrawl/as.json"),
    ),
    (
        "supabase",
        include_str!("../fixtures/oauth/supabase/prm.json"),
        include_str!("../fixtures/oauth/supabase/as.json"),
    ),
    (
        "neon",
        include_str!("../fixtures/oauth/neon/prm.json"),
        include_str!("../fixtures/oauth/neon/as.json"),
    ),
    (
        "sentry",
        include_str!("../fixtures/oauth/sentry/prm.json"),
        include_str!("../fixtures/oauth/sentry/as.json"),
    ),
    (
        "cloudflare",
        include_str!("../fixtures/oauth/cloudflare/prm.json"),
        include_str!("../fixtures/oauth/cloudflare/as.json"),
    ),
    (
        "linear",
        include_str!("../fixtures/oauth/linear/prm.json"),
        include_str!("../fixtures/oauth/linear/as.json"),
    ),
    (
        "notion",
        include_str!("../fixtures/oauth/notion/prm.json"),
        include_str!("../fixtures/oauth/notion/as.json"),
    ),
];

fn document(path: &str, body: &[u8]) -> Value {
    match path {
        PRM => {
            json!({"resource": RESOURCE, "authorization_servers":[ISSUER,"https://context7.com"],"scopes_supported":["profile","email"]})
        }
        ASM => json!({
            "issuer":ISSUER, "authorization_endpoint":AUTHORIZE, "token_endpoint":TOKEN,
            "registration_endpoint":REGISTER, "response_types_supported":["code"],
            "code_challenge_methods_supported":["S256"], "token_endpoint_auth_methods_supported":["none"],
            "scopes_supported":["profile","email","offline_access"],
            "authorization_response_iss_parameter_supported":true
        }),
        REG => {
            let registration: Value = serde_json::from_slice(body).unwrap();
            json!({"client_id":"public-client","redirect_uris":registration["redirect_uris"],
                "token_endpoint_auth_method":"none"})
        }
        EXCHANGE => json!({
            "access_token":"PRIVATE_MARKER_ACCESS","refresh_token":"PRIVATE_MARKER_REFRESH",
            "token_type":"Bearer","expires_in":3600, "scope":"profile email offline_access",
            "id_token":"PRIVATE_MARKER_ID"
        }),
        _ => panic!("unexpected HTTP request"),
    }
}

fn fixture(path: &str, body: &[u8]) -> Vec<u8> {
    if matches!(path, PROBE | "/mcp") {
        return answer(body, page("lookup"));
    }
    let data = document(path, body);
    response("200 OK", "application/json", data.to_string().as_bytes())
}

fn client(dir: &Path, server: &Server) -> RpcClient {
    let engine = engine(dir, server);
    engine
        .service
        .runtime
        .mcp
        .oauth_endpoints
        .lock()
        .unwrap()
        .insert("context7", server.base.clone());
    memory_client(engine)
}

fn request() -> Value {
    json!({"presetId":"context7","method":"oauth","expectedInstallationId":null})
}

async fn begin(client: &RpcClient, params: Value) -> (RpcSubscription, HashMap<String, String>) {
    begin_client(client, params, "public-client").await
}

async fn begin_client(
    client: &RpcClient,
    params: Value,
    expected_client_id: &str,
) -> (RpcSubscription, HashMap<String, String>) {
    let mut stream = subscribe(client, params).await;
    assert_eq!(stream.recv().await.unwrap(), json!({"stage":"checking"}));
    let event = stream.recv().await.unwrap();
    assert_eq!(event["stage"], "authorizing", "{event}");
    assert_eq!(event.as_object().unwrap().len(), 3);
    assert!(event["expiresAt"].as_u64().unwrap() > chrono::Utc::now().timestamp() as u64);
    let url = Url::parse(event["url"].as_str().unwrap()).unwrap();
    assert_eq!(url.as_str().split('?').next().unwrap(), AUTHORIZE);
    let params: HashMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!(params["resource"], RESOURCE);
    assert_eq!(params["client_id"], expected_client_id);
    assert_eq!(params["code_challenge_method"], "S256");
    assert_eq!(params["response_type"], "code");
    assert!(!params.contains_key("code_verifier") && !params.contains_key("client_secret"));
    assert!(!params["state"].is_empty());
    (stream, params)
}

fn callback(params: &HashMap<String, String>) -> Url {
    let mut url = Url::parse(&params["redirect_uri"]).unwrap();
    assert_eq!(url.host_str(), Some("127.0.0.1"));
    assert_eq!(url.path(), "/oauth/callback");
    url.query_pairs_mut()
        .append_pair("state", &params["state"])
        .append_pair("iss", ISSUER)
        .append_pair("code", "PRIVATE_MARKER_CODE");
    url
}

async fn send(url: &Url, status: StatusCode) {
    let reply = reqwest_mcp::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap()
        .get(url.clone())
        .send()
        .await
        .map_err(reqwest_mcp::Error::without_url)
        .unwrap();
    assert_eq!(reply.status(), status);
    assert_eq!(reply.headers()["cache-control"], "no-store");
    let page = reply
        .text()
        .await
        .map_err(reqwest_mcp::Error::without_url)
        .unwrap();
    assert!(!page.contains("PRIVATE_MARKER") && !page.contains("state"));
}

/// A plain GET on a raw socket, sent and left open.
async fn raw_get(url: &Url) -> tokio::net::TcpStream {
    let mut stream = tokio::net::TcpStream::connect(address(url)).await.unwrap();
    let head = format!(
        "GET {}?{} HTTP/1.1\r\nHost: {}:{}\r\n\r\n",
        url.path(),
        url.query().unwrap(),
        url.host_str().unwrap(),
        url.port().unwrap()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream
}

/// A GET read to EOF. The HTTP client stops at the declared length, so only
/// this sees a listener that resets the connection instead of closing it.
async fn send_to_end(url: &Url, status: StatusCode) {
    let mut stream = raw_get(url).await;
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .await
        .expect("the listener reset the connection");
    let response = String::from_utf8(response).unwrap();
    assert!(
        response.starts_with(&format!("HTTP/1.1 {status}\r\n")),
        "{response}"
    );
    assert!(response.ends_with("Return to Holt to check the connection."));
    assert!(!response.contains("PRIVATE_MARKER") && !response.contains("state"));
}

fn address(url: &Url) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], url.port().unwrap()))
}

async fn closed(url: &Url) {
    assert!(tokio::net::TcpStream::connect(address(url)).await.is_err());
    TcpListener::bind(address(url))
        .await
        .expect("callback port was not released");
}

#[tokio::test]
async fn discovery_rejects_unreviewed_destinations_before_registration() {
    let context7 = presets::find("context7").unwrap();
    for (path, field, bad) in [
        (PRM, "resource", json!("https://mcp.context7.com/mcp")),
        (
            PRM,
            "authorization_servers",
            json!(["https://unknown.invalid"]),
        ),
        (
            ASM,
            "issuer",
            json!("https://clerk.context7.com.evil.invalid"),
        ),
        (
            ASM,
            "authorization_endpoint",
            json!("http://clerk.context7.com/oauth/authorize"),
        ),
        (
            ASM,
            "authorization_endpoint",
            json!("https://other.context7.com/oauth/authorize"),
        ),
        (
            ASM,
            "registration_endpoint",
            json!("https://clerk.context7.com:9443/oauth/register"),
        ),
        (ASM, "registration_endpoint", Value::Null),
        (
            ASM,
            "token_endpoint",
            json!("https://other.context7.com/oauth/token"),
        ),
        (ASM, "code_challenge_methods_supported", json!(["plain"])),
        (
            ASM,
            "token_endpoint_auth_methods_supported",
            json!(["client_secret_basic"]),
        ),
    ] {
        let server = test_http::serve(move |target, body| {
            let mut data = document(target, body);
            if target == path {
                data[field] = bad.clone();
            }
            response("200 OK", "application/json", data.to_string().as_bytes())
        })
        .await;
        let dir = tempdir().unwrap();
        let pool = McpPool::load(dir.path()).unwrap();
        pool.oauth_endpoints
            .lock()
            .unwrap()
            .insert("context7", server.base.clone());
        assert_eq!(
            pool.oauth_login(context7).await.err(),
            Some(UNAVAILABLE),
            "{field}"
        );
        assert_eq!(server.requests().len(), if path == PRM { 1 } else { 2 });
        assert!(
            server
                .requests()
                .iter()
                .all(|head| head.starts_with("GET "))
        );
    }

    // Same-origin different-path token endpoint is accepted.
    let server = test_http::serve(move |target, body| {
        let mut data = document(target, body);
        if target == ASM {
            data["token_endpoint"] = json!("https://clerk.context7.com/oauth/other");
        }
        response("200 OK", "application/json", data.to_string().as_bytes())
    })
    .await;
    let dir = tempdir().unwrap();
    let pool = McpPool::load(dir.path()).unwrap();
    pool.oauth_endpoints
        .lock()
        .unwrap()
        .insert("context7", server.base.clone());
    assert!(pool.oauth_login(context7).await.is_ok());
}

#[tokio::test]
async fn redirects_and_wrong_registration_are_rejected_and_api_key_still_works() {
    let sink = test_http::serve(|_, _| response("200 OK", "text/plain", b"")).await;
    for target in [PRM, ASM, REG, EXCHANGE, "wrong_redirect"] {
        let location = sink.base.clone();
        let server = test_http::serve(move |path, body| {
            if path == target {
                return test_http::redirect(&location);
            }
            if target == "wrong_redirect" && path == REG {
                return response(
                    "201 Created",
                    "application/json",
                    br#"{"client_id":"client","redirect_uris":["http://127.0.0.1:1/other"]}"#,
                );
            }
            fixture(path, body)
        })
        .await;
        let dir = tempdir().unwrap();
        let rpc = client(dir.path(), &server);
        let stream = if target == EXCHANGE {
            let (stream, params) = begin(&rpc, request()).await;
            send(&callback(&params), StatusCode::OK).await;
            stream
        } else {
            subscribe(&rpc, request()).await
        };
        let frames = events(stream).await;
        assert_eq!(
            frames.last().unwrap(),
            &json!({"stage":"failed","code":"authUnavailable"})
        );
        assert!(sink.requests().is_empty());
        assert!(!dir.path().join("mcp-presets.json").exists());
        let key = json!({"presetId":"context7","method":"apiKey","secret":"PRIVATE_MARKER_KEY","expectedInstallationId":null});
        assert_eq!(
            events(subscribe(&rpc, key).await).await.last().unwrap()["stage"],
            "succeeded"
        );
        for head in server.requests().iter().rev().take(3) {
            assert!(head.starts_with("POST /mcp HTTP/1.1"));
            assert!(head.contains("Bearer PRIVATE_MARKER_KEY"));
        }
    }
}

#[tokio::test]
async fn forged_callbacks_cannot_consume_state_or_trigger_an_exchange() {
    let server = test_http::serve(fixture).await;
    let dir = tempdir().unwrap();
    let rpc = client(dir.path(), &server);
    let (stream, params) = begin(&rpc, request()).await;
    let url = callback(&params);
    let mut wrong = url.clone();
    wrong.set_path("/other");
    send(&wrong, StatusCode::BAD_REQUEST).await;
    for query in [
        format!("code=fake&state=wrong&iss={ISSUER}"),
        format!(
            "code=fake&state={}&iss=https://unknown.invalid",
            params["state"]
        ),
        format!("code=fake&state={}", params["state"]),
        format!("{}&code=second", url.query().unwrap()),
    ] {
        let mut forged = url.clone();
        forged.set_query(Some(&query));
        send(&forged, StatusCode::BAD_REQUEST).await;
    }
    // A head past the listener's read buffer is still unread when the 400 is
    // written.
    let mut oversized = url.clone();
    oversized.set_query(Some(&format!(
        "{}&padding={}",
        url.query().unwrap(),
        "x".repeat(8300)
    )));
    send_to_end(&oversized, StatusCode::BAD_REQUEST).await;
    assert_eq!(server.requests().len(), 3);
    send(&url, StatusCode::OK).await;
    assert_eq!(events(stream).await.last().unwrap()["stage"], "succeeded");
    closed(&url).await;
    assert_eq!(
        server
            .requests()
            .iter()
            .filter(|head| head.starts_with("POST /oauth/token "))
            .count(),
        1
    );
}

#[tokio::test]
async fn a_refused_connection_that_never_closes_does_not_block_the_real_callback() {
    let server = test_http::serve(fixture).await;
    let dir = tempdir().unwrap();
    let rpc = client(dir.path(), &server);
    let (stream, params) = begin(&rpc, request()).await;
    let url = callback(&params);
    let mut forged = url.clone();
    forged.set_query(Some("code=fake&state=wrong"));
    // The forger never closes: it may cost the real callback the drain, no more.
    let _held = raw_get(&forged).await;
    tokio::time::timeout(Duration::from_secs(5), send(&url, StatusCode::OK))
        .await
        .unwrap();
    assert_eq!(events(stream).await.last().unwrap()["stage"], "succeeded");
}

#[tokio::test]
async fn cancellation_disconnect_and_expiry_release_the_listener_without_exchange() {
    for stop in ["cancel", "disconnect", "expire", "deny"] {
        let server = test_http::serve(fixture).await;
        let dir = tempdir().unwrap();
        let rpc = client(dir.path(), &server);
        let (stream, params) = begin(&rpc, request()).await;
        let mut url = callback(&params);
        match stop {
            "cancel" => drop(stream),
            "disconnect" => {
                drop(rpc);
                let _ = stream;
            }
            "expire" => {
                tokio::time::pause();
                tokio::time::advance(LIFETIME + Duration::from_secs(1)).await;
                let frames = events(stream).await;
                tokio::time::resume();
                assert_eq!(frames, [json!({"stage":"failed","code":"authExpired"})]);
            }
            _ => {
                url.set_query(Some(&format!(
                    "state={}&iss={ISSUER}&error=access_denied&error_description=PRIVATE_MARKER",
                    params["state"]
                )));
                send(&url, StatusCode::OK).await;
                assert_eq!(
                    events(stream).await,
                    [json!({"stage":"failed","code":"authDenied"})]
                );
            }
        }
        tokio::time::timeout(Duration::from_secs(3), async {
            while TcpListener::bind(address(&url)).await.is_err() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        closed(&url).await;
        assert_eq!(server.requests().len(), 3);
        assert!(!dir.path().join("mcp-presets.json").exists());
    }
}

#[tokio::test]
async fn cancelling_during_exchange_releases_the_request_before_switching_to_api_key() {
    use tokio::sync::Notify;
    struct Closed(Arc<Notify>);
    impl Drop for Closed {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }
    let arrived = Arc::new(Notify::new());
    let disconnected = Arc::new(Notify::new());
    let started = arrived.clone();
    let ended = disconnected.clone();
    let server = test_http::serve_async(move |path, body| {
        let exchange = path == EXCHANGE;
        let reply = fixture(path, body);
        let started = started.clone();
        let ended = ended.clone();
        async move {
            if exchange {
                let _guard = Closed(ended);
                started.notify_one();
                std::future::pending::<()>().await;
            }
            reply
        }
    })
    .await;
    let dir = tempdir().unwrap();
    let rpc = client(dir.path(), &server);
    let (stream, params) = begin(&rpc, request()).await;
    let url = callback(&params);
    send(&url, StatusCode::OK).await;
    tokio::time::timeout(Duration::from_secs(3), arrived.notified())
        .await
        .unwrap();
    closed(&url).await;
    drop(stream);
    tokio::time::timeout(Duration::from_secs(3), disconnected.notified())
        .await
        .unwrap();
    assert!(installed(&rpc, "context7").await.is_null());
    let key = json!({"presetId":"context7","method":"apiKey","secret":"NEW_KEY","expectedInstallationId":null});
    assert_eq!(
        events(subscribe(&rpc, key).await).await.last().unwrap()["stage"],
        "succeeded"
    );
    assert_eq!(installed(&rpc, "context7").await["method"], "apiKey");
    closed(&url).await;
    assert!(
        server
            .requests()
            .iter()
            .all(|head| !head.contains("PRIVATE_MARKER"))
    );
}

#[tokio::test]
async fn exchange_and_probe_failures_leave_the_old_installation_unchanged() {
    for (failure, code) in [
        ("invalid_grant", "authDenied"),
        ("invalid_scope", "permissionDenied"),
        ("probe", "permissionDenied"),
    ] {
        let server = test_http::serve(move |path, body| {
            if path == PROBE {
                return response(
                    "403 Forbidden",
                    "application/json",
                    br#"{"message":"PRIVATE_MARKER"}"#,
                );
            }
            if path == EXCHANGE && failure != "probe" {
                return response(
                    "400 Bad Request",
                    "application/json",
                    json!({"error":failure,"error_description":"PRIVATE_MARKER"})
                        .to_string()
                        .as_bytes(),
                );
            }
            fixture(path, body)
        })
        .await;
        let dir = tempdir().unwrap();
        let rpc = client(dir.path(), &server);
        let key = json!({"presetId":"context7","method":"apiKey","secret":"OLD_KEY","expectedInstallationId":null});
        assert_eq!(
            events(subscribe(&rpc, key).await).await.last().unwrap()["stage"],
            "succeeded"
        );
        let old = installed(&rpc, "context7").await;
        let path = dir.path().join("mcp-presets.json");
        let original = fs::read(&path).unwrap();
        let mut replace = request();
        replace["expectedInstallationId"] = old["installationId"].clone();
        let (stream, params) = begin(&rpc, replace).await;
        let url = callback(&params);
        send(&url, StatusCode::OK).await;
        let frames = events(stream).await;
        assert_eq!(
            frames.last().unwrap(),
            &json!({"stage":"failed","code":code})
        );
        assert_eq!(frames.len(), if failure == "probe" { 2 } else { 1 });
        closed(&url).await;
        assert_eq!(installed(&rpc, "context7").await, old);
        assert_eq!(fs::read(path).unwrap(), original);
    }
}

#[tokio::test]
async fn public_registration_pkce_and_one_exchange_survive_restart_only_after_probe() {
    let server = test_http::serve(fixture).await;
    let dir = tempdir().unwrap();
    let rpc = client(dir.path(), &server);
    let (stream, params) = begin(&rpc, request()).await;
    let file = dir.path().join("mcp-presets.json");
    assert!(!file.exists());
    let url = callback(&params);
    send(&url, StatusCode::OK).await;
    assert_eq!(
        events(stream).await,
        [
            json!({"stage":"testing"}),
            json!({"stage":"succeeded","toolCount":1})
        ]
    );
    closed(&url).await;
    let heads = server.requests();
    let paths: Vec<_> = heads
        .iter()
        .map(|head| head.split_whitespace().nth(1).unwrap())
        .collect();
    assert_eq!(paths, [PRM, ASM, REG, EXCHANGE, PROBE, PROBE, PROBE]);
    for (head, path) in heads.iter().zip(paths) {
        assert_eq!(head.contains("Bearer PRIVATE_MARKER_ACCESS"), path == PROBE);
        assert!(!head.contains("PRIVATE_MARKER_REFRESH"));
    }
    let bodies = server.bodies();
    let registration: Value = serde_json::from_slice(&bodies[2]).unwrap();
    assert_eq!(
        registration["redirect_uris"],
        json!([params["redirect_uri"]])
    );
    assert_eq!(registration["token_endpoint_auth_method"], "none");
    assert_eq!(registration["application_type"], "native");
    let form: HashMap<_, _> = oauth2::url::form_urlencoded::parse(&bodies[3])
        .into_owned()
        .collect();
    assert_eq!(form["code"], "PRIVATE_MARKER_CODE");
    assert_eq!(form["client_id"], "public-client");
    assert_eq!(form["resource"], RESOURCE);
    assert_eq!(form["redirect_uri"], params["redirect_uri"]);
    assert!(!form.contains_key("client_secret"));
    assert_eq!(
        URL_SAFE_NO_PAD.encode(Sha256::digest(form["code_verifier"].as_bytes())),
        params["code_challenge"]
    );
    let raw = fs::read_to_string(file).unwrap();
    for hidden in [
        "PRIVATE_MARKER_CODE",
        "PRIVATE_MARKER_ID",
        &form["code_verifier"],
        &params["state"],
        &params["redirect_uri"],
    ] {
        assert!(!raw.contains(hidden));
    }
    let saved: Value = serde_json::from_str(&raw).unwrap();
    let record = &saved["installations"]["context7"];
    let credential = &record["credential"];
    assert_eq!(credential["issuer"], ISSUER);
    assert_eq!(credential["clientId"], "public-client");
    assert_eq!(credential["refreshToken"], "PRIVATE_MARKER_REFRESH");
    assert_eq!(credential["accessToken"], "PRIVATE_MARKER_ACCESS");
    assert!(credential["expiresAt"].as_u64().unwrap() > chrono::Utc::now().timestamp() as u64);
    let pool = McpPool::load(dir.path()).unwrap();
    let view = serde_json::to_value(pool.settings().catalog).unwrap();
    let context7 = view["presets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|preset| preset["id"] == "context7")
        .unwrap();
    assert_eq!(
        context7["installation"]["installationId"],
        record["installationId"]
    );
    assert!(!view.to_string().contains("PRIVATE_MARKER"));
    assert!(!view.to_string().contains("public-client"));
}

fn target_origins(server: &Server, mcp_path: &str) -> Vec<Origin> {
    server
        .requests()
        .into_iter()
        .filter_map(|head| {
            if let Some(line) = head
                .lines()
                .find(|line| line.to_ascii_lowercase().starts_with("x-test-target:"))
            {
                let raw = line.split_once(':').unwrap().1.trim();
                Some(Url::parse(raw).unwrap().origin())
            } else {
                let first = head.lines().next().unwrap_or("");
                let path = first.split_whitespace().nth(1).unwrap_or("");
                assert_eq!(path, mcp_path, "unexpected non-oauth request:\n{head}");
                None
            }
        })
        .collect()
}

#[tokio::test]
async fn fixtures_allow_only_reviewed_origins_and_complete_oauth() {
    for &(id, prm_raw, as_raw) in OAUTH_FIXTURES {
        let preset = presets::find(id).unwrap();
        let auth = preset.auth.unwrap();
        let Target::Https {
            url: resource_url, ..
        } = preset.target(PresetMethod::Oauth).unwrap()
        else {
            panic!("{id} missing https oauth target");
        };
        let path_and_query = |url: &Url| match url.query() {
            Some(query) => format!("{}?{query}", url.path()),
            None => url.path().to_owned(),
        };
        let resource_parsed = Url::parse(resource_url).unwrap();
        let resource_pq = path_and_query(&resource_parsed);
        let probe_pq = match preset.read_only {
            Some(param) => format!("{resource_pq}?{param}"),
            None => resource_pq.clone(),
        };
        let prm_pq = if let Some(prm_url) = auth.resource_metadata {
            path_and_query(&Url::parse(prm_url).unwrap())
        } else {
            let trimmed = resource_parsed.path().trim_matches('/');
            if trimmed.is_empty() {
                "/.well-known/oauth-protected-resource".into()
            } else {
                format!("/{}/.well-known/oauth-protected-resource", trimmed)
            }
        };
        let prm_canonical_path = {
            let trimmed = resource_parsed.path().trim_matches('/');
            if trimmed.is_empty() {
                "/.well-known/oauth-protected-resource".into()
            } else {
                format!("/.well-known/oauth-protected-resource/{trimmed}")
            }
        };
        let as_doc: Value = serde_json::from_str(as_raw).unwrap();
        let issuer_str = as_doc["issuer"].as_str().unwrap().to_owned();
        let issuer_origin = Url::parse(&issuer_str).unwrap().origin();
        let expected_origins: HashSet<Origin> = [resource_parsed.origin(), issuer_origin.clone()]
            .into_iter()
            .collect();
        let reg_path =
            path_and_query(&Url::parse(as_doc["registration_endpoint"].as_str().unwrap()).unwrap());
        let token_path =
            path_and_query(&Url::parse(as_doc["token_endpoint"].as_str().unwrap()).unwrap());
        let require_iss = as_doc
            .get("authorization_response_iss_parameter_supported")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let prm_owned = prm_raw.to_owned();
        let as_owned = as_raw.to_owned();

        let server = test_http::serve({
            let resource_pq = resource_pq.clone();
            let probe_pq = probe_pq.clone();
            let prm_pq = prm_pq.clone();
            let prm_canonical_path = prm_canonical_path.clone();
            let reg_path = reg_path.clone();
            let token_path = token_path.clone();
            move |path, body| {
                if body.is_empty() && path == resource_pq {
                    return response("401 Unauthorized", "application/json", b"{}");
                }
                if body.is_empty() && (path == prm_pq || path == prm_canonical_path) {
                    return response("200 OK", "application/json", prm_owned.as_bytes());
                }
                if body.is_empty() && path == ASM {
                    return response("200 OK", "application/json", as_owned.as_bytes());
                }
                if path == reg_path {
                    let reg: Value = serde_json::from_slice(body).unwrap();
                    let reply = json!({
                        "client_id": "fixture-client",
                        "redirect_uris": reg["redirect_uris"],
                        "token_endpoint_auth_method": reg["token_endpoint_auth_method"],
                    });
                    return response("200 OK", "application/json", reply.to_string().as_bytes());
                }
                if path == token_path {
                    let reply = json!({
                        "access_token": "PRIVATE_FIXTURE_ACCESS",
                        "refresh_token": "PRIVATE_FIXTURE_REFRESH",
                        "token_type": "Bearer",
                        "expires_in": 3600,
                    });
                    return response("200 OK", "application/json", reply.to_string().as_bytes());
                }
                if path == probe_pq {
                    return answer(body, page("lookup"));
                }
                response("404 Not Found", "application/json", b"{}")
            }
        })
        .await;

        let dir = tempdir().unwrap();
        let engine = engine(dir.path(), &server);
        engine
            .service
            .runtime
            .mcp
            .oauth_endpoints
            .lock()
            .unwrap()
            .insert(preset.id, server.base.clone());
        let rpc = memory_client(engine);
        let mut stream = subscribe(
            &rpc,
            json!({"presetId":id,"method":"oauth","expectedInstallationId":null}),
        )
        .await;
        assert_eq!(stream.recv().await.unwrap(), json!({"stage":"checking"}));
        let event = stream.recv().await.unwrap();
        assert_eq!(event["stage"], "authorizing");
        let auth_url = Url::parse(event["url"].as_str().unwrap()).unwrap();
        assert_eq!(auth_url.origin(), issuer_origin);
        let params: HashMap<_, _> = auth_url.query_pairs().into_owned().collect();
        let mut cb = Url::parse(&params["redirect_uri"]).unwrap();
        {
            let mut pairs = cb.query_pairs_mut();
            pairs.append_pair("state", &params["state"]);
            pairs.append_pair("code", "PRIVATE_FIXTURE_CODE");
            if require_iss {
                pairs.append_pair("iss", &issuer_str);
            }
        }
        send(&cb, StatusCode::OK).await;
        let frames = events(stream).await;
        assert_eq!(
            frames.last().unwrap()["stage"],
            "succeeded",
            "{id}: {frames:?}"
        );
        let seen_origins: HashSet<Origin> =
            target_origins(&server, &probe_pq).into_iter().collect();
        assert_eq!(seen_origins, expected_origins, "{id}");
    }
}

#[tokio::test]
async fn transport_rejects_unallowed_origins_without_network_io() {
    let server = test_http::serve(|_, _| panic!("unexpected request")).await;
    let preset = presets::find("context7").unwrap();
    let auth = preset.auth.unwrap();
    let transport = OAuthTransport::connect(
        RESOURCE,
        auth.resource_metadata,
        auth.issuers,
        server.base.clone(),
    )
    .unwrap();
    assert_eq!(
        transport.allowed_origins(),
        [Url::parse(RESOURCE).unwrap().origin()]
            .into_iter()
            .collect()
    );
    for bad in [
        "http://mcp.context7.com/.well-known/oauth-protected-resource/mcp/oauth",
        "https://clerk.context7.com/.well-known/oauth-authorization-server",
        "https://evil.invalid/oauth/token",
        "https://context7.com/oauth/token",
    ] {
        let req = oauth2::http::Request::builder()
            .method("GET")
            .uri(bad)
            .body(Vec::new())
            .unwrap();
        assert_eq!(transport.send(req).await.err(), Some(UNAVAILABLE), "{bad}");
    }
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn oidc_fallback_without_iss_parameter_completes_discovery_and_login() {
    let server = test_http::serve(|path, body| {
        if path == ASM {
            return response("404 Not Found", "application/json", b"{}");
        }
        if path == OIDC {
            let doc = json!({
                "issuer": ISSUER,
                "authorization_endpoint": AUTHORIZE,
                "token_endpoint": TOKEN,
                "registration_endpoint": REGISTER,
                "response_types_supported": ["code"],
                "code_challenge_methods_supported": ["S256"],
                "token_endpoint_auth_methods_supported": ["none"]
            });
            return response("200 OK", "application/json", doc.to_string().as_bytes());
        }
        fixture(path, body)
    })
    .await;
    let dir = tempdir().unwrap();
    let rpc = client(dir.path(), &server);
    let (stream, params) = begin(&rpc, request()).await;
    let mut cb = Url::parse(&params["redirect_uri"]).unwrap();
    cb.query_pairs_mut()
        .append_pair("state", &params["state"])
        .append_pair("code", "PRIVATE_MARKER_CODE");
    send(&cb, StatusCode::OK).await;
    assert_eq!(events(stream).await.last().unwrap()["stage"], "succeeded");
}

#[tokio::test]
async fn dcr_returning_client_secret_uses_client_secret_post_and_persists_secret() {
    let server = test_http::serve(|path, body| {
        if path == ASM {
            let doc = json!({
                "issuer": ISSUER,
                "authorization_endpoint": AUTHORIZE,
                "token_endpoint": TOKEN,
                "registration_endpoint": REGISTER,
                "response_types_supported": ["code"],
                "code_challenge_methods_supported": ["S256"],
                "token_endpoint_auth_methods_supported": ["client_secret_basic", "client_secret_post"],
                "authorization_response_iss_parameter_supported": true
            });
            return response("200 OK", "application/json", doc.to_string().as_bytes());
        }
        if path == REG {
            let reg: Value = serde_json::from_slice(body).unwrap();
            assert_eq!(reg["token_endpoint_auth_method"], "client_secret_post");
            let reply = json!({
                "client_id": "conf-client",
                "client_secret": "PRIVATE_MARKER_SECRET",
                "redirect_uris": reg["redirect_uris"],
                "token_endpoint_auth_method": "client_secret_post"
            });
            return response("201 Created", "application/json", reply.to_string().as_bytes());
        }
        fixture(path, body)
    })
    .await;
    let dir = tempdir().unwrap();
    let rpc = client(dir.path(), &server);
    let (stream, params) = begin_client(&rpc, request(), "conf-client").await;
    assert_eq!(params["client_id"], "conf-client");
    send(&callback(&params), StatusCode::OK).await;
    assert_eq!(events(stream).await.last().unwrap()["stage"], "succeeded");

    let token_idx = server
        .requests()
        .iter()
        .position(|head| head.starts_with("POST /oauth/token "))
        .unwrap();
    assert!(
        !server.requests()[token_idx]
            .to_lowercase()
            .contains("authorization:")
    );
    let form: HashMap<_, _> = oauth2::url::form_urlencoded::parse(&server.bodies()[token_idx])
        .into_owned()
        .collect();
    assert_eq!(form["client_id"], "conf-client");
    assert_eq!(form["client_secret"], "PRIVATE_MARKER_SECRET");

    let saved: Value =
        serde_json::from_str(&fs::read_to_string(dir.path().join("mcp-presets.json")).unwrap())
            .unwrap();
    let cred = &saved["installations"]["context7"]["credential"];
    assert_eq!(cred["clientId"], "conf-client");
    assert_eq!(cred["clientSecret"], "PRIVATE_MARKER_SECRET");
}
