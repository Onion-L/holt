use std::{
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use holt_rpc::{
    mcp::{PresetMethod, UpdateMcpPreset},
    memory_client, methods,
};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::sync::Notify;

use super::*;
use crate::{
    Clock,
    mcp::{
        preset_connect::tests::{answer, engine_with_clock, page},
        preset_store::Fault,
        presets::{CONTEXT7_ISSUER, CONTEXT7_RESOURCE, Candidate, Credential},
    },
    tools::test_http::{self, Server, response},
};

const NOW: u64 = 1_800_000_000;
const ID: &str = "context7";

fn clock() -> Clock {
    Clock::manual(chrono::DateTime::from_timestamp(NOW as i64, 0).unwrap())
}

fn load(dir: &Path, server: &Server, clock: Clock) -> Arc<McpPool> {
    let pool = McpPool::load(dir).unwrap().with_clock(clock);
    pool.probe_endpoint.set(server.base.clone()).unwrap();
    pool.oauth_endpoints
        .lock()
        .unwrap()
        .insert(ID, server.base.clone());
    Arc::new(pool)
}

fn as_metadata() -> Vec<u8> {
    let doc = json!({
        "issuer": CONTEXT7_ISSUER,
        "authorization_endpoint": "https://clerk.context7.com/oauth/authorize",
        "token_endpoint": "https://clerk.context7.com/oauth/token"
    });
    response("200 OK", "application/json", doc.to_string().as_bytes())
}

fn install(pool: &McpPool, expiry: u64) -> Uuid {
    pool.install_preset(
        ID,
        None,
        Candidate {
            method: PresetMethod::Oauth,
            credential: Some(Credential::Oauth {
                access_token: "PRIVATE_OLD".into(),
                refresh_token: Some("PRIVATE_REFRESH".into()),
                expires_at: Some(expiry),
                issuer: CONTEXT7_ISSUER.into(),
                client_id: "public-client".into(),
                client_secret: None,
                scopes: vec!["profile".into()],
            }),
            account_label: Some("team".into()),
        },
        1,
    )
    .unwrap()
}

fn replace(pool: &McpPool, id: Uuid) -> Uuid {
    pool.install_preset(
        ID,
        Some(id),
        Candidate {
            method: PresetMethod::ApiKey,
            credential: Some(Credential::ApiKey {
                api_key: "PRIVATE_API_KEY".into(),
            }),
            account_label: None,
        },
        1,
    )
    .unwrap()
}

fn writes(pool: &McpPool) -> usize {
    pool.state().presets.writes.load(Ordering::Relaxed)
}

fn row(pool: &McpPool) -> Value {
    serde_json::to_value(
        pool.settings()
            .catalog
            .presets
            .iter()
            .find(|preset| preset.id == ID)
            .unwrap(),
    )
    .unwrap()
}

fn rotated() -> Vec<u8> {
    response(
        "200 OK",
        "application/json",
        br#"{
        "access_token":"PRIVATE_NEW", "refresh_token":"PRIVATE_NEXT",
        "token_type":"Bearer", "expires_in":3600
    }"#,
    )
}

#[derive(Clone, Default)]
struct Gate {
    received: Arc<Notify>,
    release: Arc<Notify>,
}

impl Gate {
    async fn wait(&self) {
        tokio::time::timeout(Duration::from_secs(5), self.received.notified())
            .await
            .unwrap();
    }

    async fn block(&self) {
        self.received.notify_one();
        self.release.notified().await;
    }
}

async fn gated_refresh(gate: Gate) -> Server {
    test_http::serve_async(move |path, body| {
        let gate = gate.clone();
        let immediate = if path == "/.well-known/oauth-authorization-server" {
            Some(as_metadata())
        } else {
            (path != "/oauth/token").then(|| answer(body, page("lookup")))
        };
        async move {
            if let Some(reply) = immediate {
                return reply;
            }
            gate.block().await;
            rotated()
        }
    })
    .await
}

#[tokio::test]
async fn explicit_test_and_connection_share_rotation_and_restart_uses_saved_credentials() {
    let gate = Gate::default();
    let server = gated_refresh(gate.clone()).await;
    let dir = tempdir().unwrap();
    let clock = clock();
    let engine = engine_with_clock(dir.path(), &server, clock.clone());
    let pool = engine.service.runtime.mcp.clone();
    pool.oauth_endpoints
        .lock()
        .unwrap()
        .insert(ID, server.base.clone());
    let id = install(&pool, NOW);
    let client = memory_client(engine);
    let before = client
        .call(methods::GET_MCP_SETTINGS, json!({}))
        .await
        .unwrap();
    let before_row = before["presets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|preset| preset["id"] == ID)
        .unwrap();
    assert_eq!(before_row["status"], "installed");
    assert!(server.requests().is_empty());
    let test = tokio::spawn(async move {
        client
            .call(
                methods::TEST_MCP_SERVER,
                json!({"presetId":ID,"expectedInstallationId":id}),
            )
            .await
            .unwrap()
    });
    gate.wait().await;
    let open = pool.open_preset(ID, id);
    tokio::pin!(open);
    assert!(futures::poll!(&mut open).is_pending());
    pool.update_preset(UpdateMcpPreset {
        preset_id: ID.into(),
        expected_installation_id: id,
        enabled: Some(false),
        disabled_tools: Some(vec!["other".into()]),
        read_only: None,
    })
    .unwrap();
    gate.release.notify_one();
    let (_, live, tools) = open.await.unwrap();
    assert_eq!(tools.len(), 1);
    live.shutdown().await;
    assert_eq!(test.await.unwrap()["status"], "ok");
    assert_eq!(writes(&pool), 3);
    let restored = load(dir.path(), &server, clock);
    let view = row(&restored);
    assert!(!view.to_string().contains("PRIVATE"));
    let record = &view["installation"];
    assert_eq!(record["installationId"], json!(id));
    assert_eq!(record["enabled"], false);
    assert_eq!(record["disabledTools"], json!(["other"]));
    assert_eq!(record["accountLabel"], "team");
    let saved = restored.state().presets.installation(ID, id).unwrap();
    let Some(Credential::Oauth {
        refresh_token,
        scopes,
        expires_at,
        ..
    }) = saved.credential
    else {
        panic!("missing OAuth credential");
    };
    assert_eq!(refresh_token.as_deref(), Some("PRIVATE_NEXT"));
    assert_eq!(scopes, ["profile"]);
    assert_eq!(expires_at, Some(NOW + 3600));
    restored.probe_preset(ID, id).await.unwrap();
    assert_eq!(writes(&restored), 0);
    let heads = server.requests();
    assert!(heads[0].starts_with("GET /.well-known/oauth-authorization-server "));
    assert!(heads[1].starts_with("POST /oauth/token "));
    assert!(!heads[1].to_lowercase().contains("authorization:"));
    let fields = oauth2::url::form_urlencoded::parse(&server.bodies()[1])
        .into_owned()
        .collect::<std::collections::HashMap<_, _>>();
    assert_eq!(fields["refresh_token"], "PRIVATE_REFRESH");
    assert_eq!(fields["grant_type"], "refresh_token");
    assert_eq!(fields["client_id"], "public-client");
    assert_eq!(fields["resource"], CONTEXT7_RESOURCE);
    assert!(!fields.contains_key("client_secret"));
    for head in &heads[2..] {
        assert!(head.contains("Bearer PRIVATE_NEW"));
        assert!(head.starts_with("POST /mcp/oauth "));
    }
}

#[tokio::test]
async fn handshake_started_before_rotation_cannot_publish_a_stale_connection() {
    let gate = Gate::default();
    let server = test_http::serve_async({
        let gate = gate.clone();
        let lists = AtomicUsize::new(0);
        move |path, body| {
            let gate = gate.clone();
            let discovery = path == "/.well-known/oauth-authorization-server";
            let refresh = path == "/oauth/token";
            let first_list = !discovery
                && !refresh
                && serde_json::from_slice::<Value>(body).unwrap()["method"] == "tools/list"
                && lists.fetch_add(1, Ordering::Relaxed) == 0;
            let reply = if discovery {
                as_metadata()
            } else if refresh {
                rotated()
            } else {
                answer(body, page("lookup"))
            };
            async move {
                if first_list {
                    gate.block().await;
                }
                reply
            }
        }
    })
    .await;
    let dir = tempdir().unwrap();
    let clock = clock();
    let pool = load(dir.path(), &server, clock.clone());
    let id = install(&pool, NOW + 1);
    let old = tokio::spawn({
        let pool = pool.clone();
        async move { pool.open_preset(ID, id).await.err() }
    });
    gate.wait().await;
    clock.advance(chrono::Duration::seconds(1));
    pool.probe_preset(ID, id).await.unwrap();
    gate.release.notify_one();
    assert_eq!(old.await.unwrap(), Some(PresetError::StaleInstallation));
    assert_eq!(writes(&pool), 2);
}

#[tokio::test]
async fn late_rotation_cannot_replace_another_account_or_restore_a_removed_installation() {
    for remove in [true, false] {
        let gate = Gate::default();
        let server = gated_refresh(gate.clone()).await;
        let dir = tempdir().unwrap();
        let pool = load(dir.path(), &server, clock());
        let id = install(&pool, NOW);
        let request = tokio::spawn({
            let pool = pool.clone();
            async move { pool.probe_preset(ID, id).await }
        });
        gate.wait().await;
        let expected = if remove {
            pool.remove_preset(ID, id).unwrap();
            None
        } else {
            Some(replace(&pool, id))
        };
        gate.release.notify_one();
        assert_eq!(request.await.unwrap(), Err(PresetError::StaleInstallation));
        assert_eq!(writes(&pool), 2);
        let restored = load(dir.path(), &server, clock());
        assert_eq!(restored.state().presets.identity(ID).unwrap(), expected);
        assert_eq!(
            server
                .requests()
                .iter()
                .filter(|head| head.starts_with("POST /oauth/token "))
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn failed_save_blocks_reuse_of_the_consumed_refresh_token_until_reauthorization() {
    let server = test_http::serve(|path, _| {
        if path == "/.well-known/oauth-authorization-server" {
            return as_metadata();
        }
        assert_eq!(path, "/oauth/token");
        rotated()
    })
    .await;
    let dir = tempdir().unwrap();
    let pool = load(dir.path(), &server, clock());
    let id = install(&pool, NOW);
    pool.state().presets.fault = Some(Fault::Replace);
    for _ in 0..2 {
        assert_eq!(
            pool.probe_preset(ID, id).await,
            Err(PresetError::RefreshSaveFailed)
        );
        assert_eq!(row(&pool)["status"], "needsAuth");
        assert_eq!(row(&pool)["authError"], "refreshSaveFailed");
        assert_eq!(
            row(&pool)["installation"]["repairHint"],
            "checkStorageAndReconnect"
        );
    }
    assert_eq!(
        server
            .requests()
            .iter()
            .filter(|head| head.starts_with("POST /oauth/token "))
            .count(),
        1
    );
    assert_eq!(writes(&pool), 2);
    for current in [&pool, &load(dir.path(), &server, clock())] {
        let saved = current.state().presets.installation(ID, id).unwrap();
        assert!(matches!(saved.credential,
            Some(Credential::Oauth { access_token, .. }) if access_token == "PRIVATE_OLD"
        ));
    }
    pool.state().presets.fault = None;
    replace(&pool, id);
    assert_eq!(row(&pool)["status"], "installed");
    assert!(row(&pool).get("authError").is_none());
}

#[tokio::test]
async fn expired_device_token_needs_explicit_login_without_contacting_github() {
    let server = test_http::serve(|_, _| panic!("unexpected network request")).await;
    let dir = tempdir().unwrap();
    let clock = clock();
    let pool = load(dir.path(), &server, clock.clone());
    let id = pool
        .install_preset(
            "github",
            None,
            Candidate {
                method: PresetMethod::Device,
                credential: Some(Credential::Device {
                    access_token: "PRIVATE_DEVICE".into(),
                    expires_at: Some(NOW + 1),
                    scopes: vec!["repo".into()],
                }),
                account_label: None,
            },
            1,
        )
        .unwrap();
    assert!(pool.settings().catalog.presets[0].auth_error.is_none());
    clock.advance(chrono::Duration::seconds(1));
    assert_eq!(
        pool.settings().catalog.presets[0].auth_error,
        Some(PresetError::AuthExpired)
    );
    assert_eq!(
        pool.probe_preset("github", id).await,
        Err(PresetError::AuthExpired)
    );
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn timed_out_refresh_can_retry_but_a_revoked_grant_requires_login() {
    let received = Arc::new(Notify::new());
    let server = test_http::serve({
        let received = received.clone();
        let attempts = AtomicUsize::new(0);
        move |path, _| {
            if path == "/.well-known/oauth-authorization-server" {
                return as_metadata();
            }
            assert_eq!(path, "/oauth/token");
            if attempts.fetch_add(1, Ordering::Relaxed) == 0 {
                received.notify_one();
                return vec![];
            }
            response(
                "400 Bad Request",
                "application/json",
                br#"{"error":"invalid_grant","error_description":"PRIVATE"}"#,
            )
        }
    })
    .await;
    let dir = tempdir().unwrap();
    let pool = load(dir.path(), &server, clock());
    let id = install(&pool, NOW);
    let request = tokio::spawn({
        let pool = pool.clone();
        async move { pool.probe_preset(ID, id).await }
    });
    tokio::time::timeout(Duration::from_secs(5), received.notified())
        .await
        .unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(31)).await;
    assert_eq!(request.await.unwrap(), Err(PresetError::Timeout));
    tokio::time::resume();
    assert_eq!(row(&pool)["status"], "installed");
    assert!(row(&pool).get("authError").is_none());
    for _ in 0..2 {
        assert_eq!(
            pool.probe_preset(ID, id).await,
            Err(PresetError::AuthDenied)
        );
        assert_eq!(row(&pool)["status"], "needsAuth");
        assert_eq!(row(&pool)["authError"], "authDenied");
    }
    let token_indices: Vec<_> = server
        .requests()
        .iter()
        .enumerate()
        .filter_map(|(idx, head)| head.starts_with("POST /oauth/token ").then_some(idx))
        .collect();
    assert_eq!(token_indices.len(), 2);
    assert_eq!(
        server.bodies()[token_indices[0]],
        server.bodies()[token_indices[1]]
    );
    assert_eq!(writes(&pool), 1);
}

#[tokio::test]
async fn a_rejected_handshake_can_refresh_once_but_a_second_401_stops_it() {
    let server = test_http::serve(|path, _| {
        if path == "/.well-known/oauth-authorization-server" {
            return as_metadata();
        }
        if path == "/oauth/token" {
            rotated()
        } else {
            response("401 Unauthorized", "application/json", b"{}")
        }
    })
    .await;
    let dir = tempdir().unwrap();
    let pool = load(dir.path(), &server, clock());
    let id = install(&pool, NOW + 60);
    assert_eq!(
        pool.probe_preset(ID, id).await,
        Err(PresetError::AuthDenied)
    );
    assert_eq!(row(&pool)["status"], "needsAuth");
    let requests = server.requests();
    assert_eq!(requests.len(), 4);
    assert!(requests[0].contains("Bearer PRIVATE_OLD"));
    assert!(requests[1].starts_with("GET /.well-known/oauth-authorization-server "));
    assert!(requests[2].starts_with("POST /oauth/token "));
    assert!(requests[3].contains("Bearer PRIVATE_NEW"));
    let new_id = replace(&pool, id);
    assert_eq!(
        pool.probe_preset(ID, new_id).await,
        Err(PresetError::AuthDenied)
    );
    assert_eq!(server.requests().len(), 5);
    assert_eq!(row(&pool)["authError"], "authDenied");
}

async fn gated_call(gate: Gate, status: &'static str) -> Server {
    test_http::serve_async(move |path, body| {
        let gate = gate.clone();
        let result = if path == "/.well-known/oauth-authorization-server" {
            Some(as_metadata())
        } else if path == "/oauth/token" {
            Some(rotated())
        } else if serde_json::from_slice::<Value>(body).unwrap()["method"] == "tools/call" {
            None
        } else {
            Some(answer(body, page("lookup")))
        };
        async move {
            if let Some(result) = result {
                return result;
            }
            gate.block().await;
            response(status, "application/json", br#"{"error":"PRIVATE"}"#)
        }
    })
    .await
}

fn calls(server: &Server) -> usize {
    server
        .bodies()
        .iter()
        .filter(|body| {
            serde_json::from_slice::<Value>(body).is_ok_and(|json| json["method"] == "tools/call")
        })
        .count()
}

#[tokio::test]
async fn a_single_repository_denial_preserves_the_github_account() {
    let gate = Gate::default();
    let server = gated_call(gate.clone(), "403 Forbidden").await;
    let dir = tempdir().unwrap();
    let pool = load(dir.path(), &server, clock());
    let id = pool
        .install_preset(
            "github",
            None,
            Candidate {
                method: PresetMethod::Token,
                credential: Some(Credential::Token {
                    token: "PRIVATE_PAT".into(),
                }),
                account_label: None,
            },
            1,
        )
        .unwrap();
    let (_, live, _) = pool.open_preset("github", id).await.unwrap();
    gate.release.notify_one();
    let error = live.call_text("lookup", &json!({})).await.unwrap_err();
    assert!(error.contains("Permission denied"));
    assert!(!error.contains("PRIVATE"));
    assert!(pool.settings().catalog.presets[0].auth_error.is_none());
    assert_eq!(calls(&server), 1);
    live.shutdown().await;
}

#[tokio::test]
async fn tool_401_only_rejects_its_own_credential_version_and_never_replays() {
    for change in ["current", "refresh", "replace", "remove"] {
        let gate = Gate::default();
        let server = gated_call(gate.clone(), "401 Unauthorized").await;
        let dir = tempdir().unwrap();
        let clock = clock();
        let pool = load(dir.path(), &server, clock.clone());
        let id = install(&pool, NOW + 1);
        let (version, live, _) = pool.open_preset(ID, id).await.unwrap();
        let call = tokio::spawn(async move {
            let error = live.call_text("lookup", &json!({})).await.unwrap_err();
            live.shutdown().await;
            error
        });
        gate.wait().await;
        match change {
            "refresh" => {
                clock.advance(chrono::Duration::seconds(1));
                pool.probe_preset(ID, id).await.unwrap();
            }
            "replace" => {
                replace(&pool, id);
            }
            "remove" => pool.remove_preset(ID, id).unwrap(),
            _ => {}
        }
        gate.release.notify_one();
        let error = call.await.unwrap();
        assert!(error.contains("authorization"));
        assert!(!error.contains("PRIVATE"));
        assert_eq!(calls(&server), 1);
        assert_eq!(
            server
                .requests()
                .iter()
                .filter(|head| head.starts_with("POST /oauth/token "))
                .count(),
            usize::from(change == "refresh")
        );
        assert_eq!(
            pool.record_tool_count(ID, version, 999),
            Err(PresetError::StaleInstallation)
        );
        let view = row(&pool);
        match change {
            "current" => assert_eq!(view["authError"], "authDenied"),
            "remove" => assert_eq!(view["status"], "available"),
            _ => assert_eq!(view["status"], "installed"),
        }
    }
}

#[tokio::test]
async fn refresh_restores_and_preserves_client_secret() {
    let server = test_http::serve(|path, body| {
        if path == "/.well-known/oauth-authorization-server" {
            let doc = json!({
                "issuer": CONTEXT7_ISSUER,
                "authorization_endpoint": "https://clerk.context7.com/oauth/authorize",
                "token_endpoint": "https://clerk.context7.com/oauth/token",
                "token_endpoint_auth_methods_supported": ["client_secret_basic", "client_secret_post"]
            });
            return response("200 OK", "application/json", doc.to_string().as_bytes());
        }
        if path == "/oauth/token" {
            return rotated();
        }
        answer(body, page("lookup"))
    })
    .await;
    let dir = tempdir().unwrap();
    let pool = load(dir.path(), &server, clock());
    let id = pool
        .install_preset(
            ID,
            None,
            Candidate {
                method: PresetMethod::Oauth,
                credential: Some(Credential::Oauth {
                    access_token: "PRIVATE_OLD".into(),
                    refresh_token: Some("PRIVATE_REFRESH".into()),
                    expires_at: Some(NOW),
                    issuer: CONTEXT7_ISSUER.into(),
                    client_id: "confidential-client".into(),
                    client_secret: Some("PRIVATE_CLIENT_SECRET".into()),
                    scopes: vec!["profile".into()],
                }),
                account_label: None,
            },
            1,
        )
        .unwrap();

    pool.probe_preset(ID, id).await.unwrap();

    let heads = server.requests();
    let token_idx = heads
        .iter()
        .position(|head| head.starts_with("POST /oauth/token "))
        .unwrap();
    assert!(!heads[token_idx].to_lowercase().contains("authorization:"));
    let fields: std::collections::HashMap<_, _> =
        oauth2::url::form_urlencoded::parse(&server.bodies()[token_idx])
            .into_owned()
            .collect();
    assert_eq!(fields["client_id"], "confidential-client");
    assert_eq!(fields["client_secret"], "PRIVATE_CLIENT_SECRET");
    assert_eq!(fields["refresh_token"], "PRIVATE_REFRESH");

    let saved = pool.state().presets.installation(ID, id).unwrap();
    let Some(Credential::Oauth {
        client_secret,
        access_token,
        ..
    }) = saved.credential
    else {
        panic!("expected OAuth credential");
    };
    assert_eq!(access_token, "PRIVATE_NEW");
    assert_eq!(client_secret.as_deref(), Some("PRIVATE_CLIENT_SECRET"));
    assert!(!row(&pool).to_string().contains("PRIVATE"));
}
