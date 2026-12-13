use std::sync::Barrier;

use holt_rpc::mcp::{PresetMethod, PresetStatus};
use serde_json::{Value, json};
use tempfile::tempdir;

use super::*;
use crate::mcp::{McpPool, config};

const MANUAL: &[u8] = br#"{ "mcpServers": { "mine": {"command":"unused"} } }"#;

fn token(value: &str) -> Candidate {
    Candidate {
        method: PresetMethod::Token,
        credential: Some(Credential::Token {
            token: value.into(),
        }),
        account_label: None,
    }
}

fn oauth(value: &str) -> Credential {
    Credential::Oauth {
        access_token: value.into(),
        refresh_token: Some(format!("refresh-{value}")),
        expires_at: Some(1893456000),
        issuer: "https://clerk.context7.com".into(),
        client_id: "client_MARKER".into(),
        client_secret: None,
        scopes: vec!["scope_MARKER".into()],
    }
}

fn context7(value: &str) -> Candidate {
    Candidate {
        method: PresetMethod::Oauth,
        credential: Some(oauth(value)),
        account_label: Some("verified-team".into()),
    }
}

fn disk(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

#[test]
fn missing_store_stays_absent_and_manual_config_is_independent() {
    let dir = tempdir().unwrap();
    let manual = dir.path().join(config::FILE_NAME);
    for has_manual in [false, true] {
        if has_manual {
            fs::write(&manual, MANUAL).unwrap();
        }
        for _ in 0..2 {
            let pool = McpPool::load(dir.path()).unwrap();
            let settings = pool.settings().catalog;
            assert_eq!(settings.preset_error, None);
            assert_eq!(settings.presets.len(), super::super::presets::CATALOG.len());
            assert!(
                settings
                    .presets
                    .iter()
                    .all(|preset| preset.status == PresetStatus::Available
                        && preset.installation.is_none())
            );
            assert_eq!(pool.state().definitions().contains_key("mine"), has_manual);
            assert!(!dir.path().join(FILE_NAME).exists());
        }
    }
    let pool = McpPool::load(dir.path()).unwrap();
    pool.install_preset("github", None, token("TOKEN_MARKER"), 1)
        .unwrap();
    let pool = McpPool::load(dir.path()).unwrap();
    assert_eq!(pool.state().definitions().len(), 1);
    assert!(pool.state().definitions().contains_key("mine"));
    assert_eq!(fs::read(manual).unwrap(), MANUAL);
    assert!(config::parse_file(&fs::read(dir.path().join(FILE_NAME)).unwrap()).is_err());
}

#[test]
fn retired_records_survive_writes_verbatim_but_are_never_active() {
    let dir = tempdir().unwrap();
    let path = dir.path().join(FILE_NAME);
    let retired = r#"{"method": "retired", "opaque": [1.000, "PRIVATE_MARKER"]}"#;
    fs::write(
        &path,
        format!(r#"{{"schemaVersion":1,"installations":{{"old":{retired}}}}}"#),
    )
    .unwrap();
    let store = PresetStore::load(dir.path());
    assert_eq!(
        store.install("old", None, token("foo")),
        Err(PresetError::InvalidParams)
    );
    store
        .install("github", None, token("TOKEN_MARKER"))
        .unwrap();
    assert!(fs::read_to_string(&path).unwrap().contains(retired));
    let settings = PresetStore::load(dir.path()).settings();
    assert_eq!(settings.presets.len(), super::super::presets::CATALOG.len());
    assert!(!serde_json::to_string(&settings).unwrap().contains("MARKER"));
    assert_eq!(settings.presets[0].status, PresetStatus::Installed);
}

#[test]
fn damaged_future_or_unreadable_store_blocks_writes_without_leaking_or_touching_manual() {
    let dir = tempdir().unwrap();
    let path = dir.path().join(FILE_NAME);
    let manual = dir.path().join(config::FILE_NAME);
    fs::write(&manual, MANUAL).unwrap();
    for (data, error) in [
        ("{broken_MARKER", PresetError::StoreInvalid),
        (
            r#"{"schemaVersion":9,"future":"MARKER"}"#,
            PresetError::StoreTooNew,
        ),
        (
            r#"{"schemaVersion":1,"installations":{"github":{"method":"MARKER"}}}"#,
            PresetError::StoreInvalid,
        ),
        (
            r#"{"schemaVersion":1,"installations":{"old":{},"old":{}}}"#,
            PresetError::StoreInvalid,
        ),
        (
            r#"{"schemaVersion":0,"installations":{}}"#,
            PresetError::StoreInvalid,
        ),
        (
            r#"{"schemaVersion":1,"installations":[]}"#,
            PresetError::StoreInvalid,
        ),
        (r#"{"schemaVersion":1}"#, PresetError::StoreInvalid),
        (r#"{"installations":{}}"#, PresetError::StoreInvalid),
        (
            r#"{"schemaVersion":1,"installations":{},"url":"MARKER"}"#,
            PresetError::StoreInvalid,
        ),
        ("", PresetError::StoreUnreadable),
    ] {
        if data.is_empty() {
            fs::remove_file(&path).unwrap();
            fs::create_dir(&path).unwrap();
        } else {
            fs::write(&path, data).unwrap();
        }
        for _ in 0..2 {
            let pool = McpPool::load(dir.path()).unwrap();
            let settings = pool.settings().catalog;
            assert_eq!(settings.preset_error, Some(error));
            assert!(
                settings
                    .presets
                    .iter()
                    .all(|preset| preset.installation.is_none())
            );
            assert!(!serde_json::to_string(&settings).unwrap().contains("MARKER"));
            assert_eq!(
                pool.install_preset("github", None, token("NEW_MARKER"), 1),
                Err(error)
            );
            assert!(pool.state().definitions().contains_key("mine"));
            assert_eq!(fs::read(&manual).unwrap(), MANUAL);
            if data.is_empty() {
                assert!(path.is_dir());
            } else {
                assert_eq!(fs::read(&path).unwrap(), data.as_bytes());
            }
        }
    }
}

#[test]
fn installation_map_requires_objects_and_distinct_identities() {
    let dir = tempdir().unwrap();
    let path = dir.path().join(FILE_NAME);
    let identity = Uuid::new_v4();
    for entries in [
        json!({"retired":null}),
        json!({"deepwiki":[identity,"direct",true,[],null,null]}),
        json!({
            "deepwiki":{"installationId":identity,"method":"direct","enabled":true,"disabledTools":[]},
            "figma":{"installationId":identity,"method":"desktop","enabled":true,"disabledTools":[]}
        }),
    ] {
        fs::write(
            &path,
            json!({"schemaVersion":1,"installations":entries}).to_string(),
        )
        .unwrap();
        assert_eq!(
            PresetStore::load(dir.path()).settings().preset_error,
            Some(PresetError::StoreInvalid)
        );
    }
}

#[test]
fn strict_records_reject_untrusted_destinations_credentials_and_identities() {
    let dir = tempdir().unwrap();
    let path = dir.path().join(FILE_NAME);
    let store = PresetStore::load(dir.path());
    store
        .install("context7", None, context7("ACCESS_MARKER"))
        .unwrap();
    let original = disk(&path);
    for (field, invalid) in [
        ("/installationId", json!("invalid")),
        ("/installationId", json!(Uuid::nil())),
        ("/method", json!("device")),
        ("/method", json!("apiKey")),
        ("/disabledTools", json!(["not legal"])),
        ("/credential", Value::Null),
        (
            "/credential/issuer",
            json!("https://clerk.context7.com.evil.example"),
        ),
        ("/credential/clientId", json!("https://evil.example")),
        ("/credential/refreshToken", json!("")),
        ("/credential/accessToken", json!("\n")),
        ("/credential/type", json!("token")),
    ] {
        let mut bad = original.clone();
        *bad["installations"]["context7"].pointer_mut(field).unwrap() = invalid;
        fs::write(&path, bad.to_string()).unwrap();
        assert_eq!(
            PresetStore::load(dir.path()).settings().preset_error,
            Some(PresetError::StoreInvalid),
            "{field}"
        );
    }
    for field in [
        "command",
        "url",
        "headers",
        "tokenEndpoint",
        "deviceCode",
        "toolCount",
        "toolNames",
    ] {
        for location in [
            "/installations/context7",
            "/installations/context7/credential",
        ] {
            let mut bad = original.clone();
            bad.pointer_mut(location).unwrap()[field] = json!("MARKER");
            fs::write(&path, bad.to_string()).unwrap();
            assert_eq!(
                PresetStore::load(dir.path()).settings().preset_error,
                Some(PresetError::StoreInvalid),
                "{location}/{field}"
            );
        }
    }
    assert_eq!(
        store.install(
            "github",
            None,
            Candidate {
                method: PresetMethod::Device,
                credential: Some(Credential::Device {
                    expires_at: None,
                    access_token: "TOKEN_MARKER".into(),
                    scopes: vec!["admin:org".into()]
                }),
                account_label: None,
            }
        ),
        Err(PresetError::InvalidParams)
    );
    assert_eq!(
        store.install("deepwiki", None, token("TOKEN_MARKER")),
        Err(PresetError::InvalidParams)
    );
}

#[test]
fn only_whitelisted_fields_reach_settings_after_restart() {
    let dir = tempdir().unwrap();
    let store = PresetStore::load(dir.path());
    let credential = oauth("OAUTH_MARKER");
    assert!(!format!("{credential:?}").contains("MARKER"));
    store
        .install(
            "github",
            None,
            Candidate {
                method: PresetMethod::Device,
                credential: Some(Credential::Device {
                    expires_at: None,
                    access_token: "DEVICE_MARKER".into(),
                    scopes: vec!["repo".into()],
                }),
                account_label: None,
            },
        )
        .unwrap();
    let identity = store
        .install("context7", None, context7("OAUTH_MARKER"))
        .unwrap();
    for (id, method) in [
        ("deepwiki", PresetMethod::Direct),
        ("playwright", PresetMethod::Local),
        ("figma", PresetMethod::Desktop),
    ] {
        store
            .install(
                id,
                None,
                Candidate {
                    method,
                    credential: None,
                    account_label: None,
                },
            )
            .unwrap();
        assert!(
            disk(&store.path)["installations"][id]
                .get("credential")
                .is_none()
        );
    }
    let settings = PresetStore::load(dir.path()).settings();
    for id in ["github", "playwright", "context7", "deepwiki", "figma"] {
        assert_eq!(
            settings
                .presets
                .iter()
                .find(|preset| preset.id == id)
                .unwrap()
                .status,
            PresetStatus::Installed,
            "{id}"
        );
    }
    let public = serde_json::to_value(&settings).unwrap();
    let context7_view = public["presets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|preset| preset["id"] == "context7")
        .unwrap();
    assert_eq!(
        *context7_view,
        json!({
            "id":"context7",
            "displayName":"Context7",
            "category":"docs",
            "methods":["oauth","apiKey"],
            "endpoint":"https://mcp.context7.com/mcp/oauth",
            "keyUrl":"https://context7.com/dashboard",
            "authHosts":["clerk.context7.com"],
            "nodeMin":null,
            "status":"installed",
            "installation":{"installationId":identity,"method":"oauth","enabled":true,"disabledTools":[],"readOnly":null,"accountLabel":"verified-team"}
        })
    );
    for marker in [
        "MARKER",
        "credential",
        "--isolated",
        "issuer",
        "clientId",
        "scopes",
        "accessToken",
        "refreshToken",
    ] {
        assert!(!public.to_string().contains(marker));
    }
    assert_eq!(
        serde_json::from_value::<PresetSettings>(public).unwrap(),
        settings
    );
}

#[test]
fn replacement_preserves_latest_choices_and_rejects_late_writes_even_after_reinstall() {
    let dir = tempdir().unwrap();
    let store = PresetStore::load(dir.path());
    let first = store
        .install("context7", None, context7("FIRST_MARKER"))
        .unwrap();
    let replacement = Candidate {
        method: PresetMethod::ApiKey,
        credential: Some(Credential::ApiKey {
            api_key: "SECOND_MARKER".into(),
        }),
        account_label: None,
    };
    store
        .update("context7", first, Some(false), None, None)
        .unwrap();
    store
        .update(
            "context7",
            first,
            None,
            Some(vec!["lookup".into(), "lookup".into()]),
            None,
        )
        .unwrap();
    assert_eq!(
        store.update("context7", first, None, Some(vec!["bad tool".into()]), None),
        Err(PresetError::InvalidParams)
    );
    assert_eq!(
        store.update("context7", first, None, None, Some(false)),
        Err(PresetError::InvalidParams)
    );
    store
        .refresh("context7", first, oauth("ROTATED_MARKER"))
        .unwrap();
    let store = PresetStore::load(dir.path());
    let data = disk(&store.path);
    assert_eq!(
        data["installations"]["context7"]["credential"]["refreshToken"],
        "refresh-ROTATED_MARKER"
    );
    assert!(!data.to_string().contains("FIRST_MARKER"));
    let second = store.install("context7", Some(first), replacement).unwrap();
    assert_ne!(first, second);
    let store = PresetStore::load(dir.path());
    let installed = store
        .settings()
        .presets
        .into_iter()
        .find(|preset| preset.id == "context7")
        .unwrap()
        .installation
        .unwrap();
    assert_eq!(installed.installation_id, second);
    assert_eq!(installed.account_label, None);
    assert!(!installed.enabled);
    assert_eq!(installed.disabled_tools, ["lookup"]);
    assert!(!disk(&store.path).to_string().contains("ROTATED_MARKER"));
    let reject_stale = |old| {
        let before = fs::read(&store.path).unwrap();
        let stale = PresetError::StaleInstallation;
        assert_eq!(
            store.install("context7", Some(old), context7("LATE")),
            Err(stale)
        );
        assert_eq!(store.refresh("context7", old, oauth("LATE")), Err(stale));
        assert_eq!(
            store.update("context7", old, Some(true), None, None),
            Err(stale)
        );
        assert_eq!(store.remove("context7", old), Err(stale));
        assert_eq!(fs::read(&store.path).unwrap(), before);
    };
    reject_stale(first);
    store.remove("context7", second).unwrap();
    assert_eq!(
        disk(&store.path),
        json!({"schemaVersion":1,"installations":{}})
    );
    reject_stale(second);
    let third = store
        .install("context7", None, context7("THIRD_MARKER"))
        .unwrap();
    assert_ne!(third, second);
    reject_stale(second);
    let installed = PresetStore::load(dir.path())
        .settings()
        .presets
        .into_iter()
        .find(|preset| preset.id == "context7")
        .unwrap()
        .installation
        .unwrap();
    assert!(installed.enabled && installed.disabled_tools.is_empty());
    assert_eq!(installed.installation_id, third);
}

#[test]
fn failed_writes_keep_the_old_snapshot_and_leave_no_temp_files() {
    let dir = tempdir().unwrap();
    let mut store = PresetStore::load(dir.path());
    let first = store.install("github", None, token("OLD_MARKER")).unwrap();
    let original = fs::read(&store.path).unwrap();
    let settings = store.settings();
    for fault in [Fault::Create, Fault::Write, Fault::Replace] {
        store.fault = Some(fault);
        let error = store
            .install("github", Some(first), token("NEW_MARKER"))
            .unwrap_err();
        assert_eq!(serde_json::to_value(error).unwrap(), "saveFailed");
        assert_eq!(store.settings(), settings);
        assert_eq!(PresetStore::load(dir.path()).settings(), settings);
        assert_eq!(fs::read(&store.path).unwrap(), original);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
    store.fault = None;
    store
        .install("github", Some(first), token("NEW_MARKER"))
        .unwrap();
    assert_ne!(store.settings(), settings);
    assert_eq!(store.settings(), PresetStore::load(dir.path()).settings());
}

#[test]
fn racing_replacements_publish_only_one_complete_snapshot() {
    let dir = tempdir().unwrap();
    let store = PresetStore::load(dir.path());
    let first = store.install("github", None, token("old")).unwrap();
    let start = Barrier::new(3);
    std::thread::scope(|scope| {
        let writers = ["left", "right"].map(|secret| {
            let start = &start;
            let store = &store;
            scope.spawn(move || {
                start.wait();
                (secret, store.install("github", Some(first), token(secret)))
            })
        });
        start.wait();
        let observed = disk(&store.path);
        let results = writers.map(|writer| writer.join().unwrap());
        let (secret, identity) = results.iter().find(|(_, result)| result.is_ok()).unwrap();
        assert_eq!(
            results
                .iter()
                .filter(|(_, result)| *result == Err(PresetError::StaleInstallation))
                .count(),
            1
        );
        let final_state = disk(&store.path);
        let record = &final_state["installations"]["github"];
        assert_eq!(record["installationId"], json!(identity.unwrap()));
        assert_eq!(record["credential"]["token"], *secret);
        if observed != final_state {
            let previous = &observed["installations"]["github"];
            assert_eq!(previous["installationId"], json!(first));
            assert_eq!(previous["credential"]["token"], "old");
        }
        assert_eq!(PresetStore::load(dir.path()).settings(), store.settings());
    });
}

#[cfg(unix)]
#[test]
fn private_at_creation_and_repaired_on_load() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempdir().unwrap();
    let store = PresetStore::load(dir.path());
    store.install("github", None, token("PRIVATE")).unwrap();
    let mode = || fs::metadata(&store.path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(), 0o600);
    fs::set_permissions(&store.path, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(PresetStore::load(dir.path()).settings(), store.settings());
    assert_eq!(mode(), 0o600);
}

#[test]
fn legacy_five_preset_store_without_new_fields_stays_valid_and_rejects_bad_client_secrets() {
    let dir = tempdir().unwrap();
    let path = dir.path().join(FILE_NAME);
    let legacy = json!({
        "schemaVersion": 1,
        "installations": {
            "github": {
                "installationId": Uuid::new_v4(),
                "method": "device",
                "enabled": true,
                "disabledTools": [],
                "credential": {
                    "type": "device",
                    "accessToken": "DEVICE_MARKER",
                    "scopes": ["repo"]
                }
            },
            "context7": {
                "installationId": Uuid::new_v4(),
                "method": "oauth",
                "enabled": true,
                "disabledTools": [],
                "credential": {
                    "type": "oauth",
                    "accessToken": "OAUTH_MARKER",
                    "refreshToken": "REFRESH_MARKER",
                    "issuer": "https://clerk.context7.com",
                    "clientId": "public-client",
                    "scopes": ["profile", "email"]
                }
            },
            "deepwiki": {
                "installationId": Uuid::new_v4(),
                "method": "direct",
                "enabled": true,
                "disabledTools": []
            },
            "playwright": {
                "installationId": Uuid::new_v4(),
                "method": "local",
                "enabled": true,
                "disabledTools": []
            },
            "figma": {
                "installationId": Uuid::new_v4(),
                "method": "desktop",
                "enabled": true,
                "disabledTools": []
            }
        }
    });
    fs::write(&path, legacy.to_string()).unwrap();
    let store = PresetStore::load(dir.path());
    let settings = store.settings();
    assert_eq!(settings.preset_error, None);
    for id in ["github", "playwright", "context7", "deepwiki", "figma"] {
        let preset = settings.presets.iter().find(|p| p.id == id).unwrap();
        assert_eq!(preset.status, PresetStatus::Installed, "{id}");
        let installation_id = preset.installation.as_ref().unwrap().installation_id;
        assert_eq!(
            store.installation(id, installation_id).unwrap().read_only,
            None
        );
    }

    // Invalid client_secret on install or on disk is rejected.
    for bad_secret in ["", "bad secret", "line\nbreak"] {
        let mut cred = oauth("OAUTH_MARKER");
        if let Credential::Oauth { client_secret, .. } = &mut cred {
            *client_secret = Some(bad_secret.into());
        }
        assert_eq!(
            store.install(
                "context7",
                Some(
                    settings
                        .presets
                        .iter()
                        .find(|p| p.id == "context7")
                        .unwrap()
                        .installation
                        .as_ref()
                        .unwrap()
                        .installation_id
                ),
                Candidate {
                    method: PresetMethod::Oauth,
                    credential: Some(cred),
                    account_label: None,
                },
            ),
            Err(PresetError::InvalidParams)
        );
    }

    // Refresh cannot add, change, or drop client_secret.
    let context7_id = settings
        .presets
        .iter()
        .find(|p| p.id == "context7")
        .unwrap()
        .installation
        .as_ref()
        .unwrap()
        .installation_id;
    let mut added_secret = oauth("NEXT_MARKER");
    if let Credential::Oauth { client_secret, .. } = &mut added_secret {
        *client_secret = Some("SECRET_MARKER".into());
    }
    assert_eq!(
        store.refresh("context7", context7_id, added_secret),
        Err(PresetError::InvalidParams)
    );
    let with_secret = Candidate {
        method: PresetMethod::Oauth,
        credential: Some(Credential::Oauth {
            access_token: "ACCESS_1".into(),
            refresh_token: Some("REFRESH_1".into()),
            expires_at: None,
            issuer: "https://clerk.context7.com".into(),
            client_id: "client_1".into(),
            client_secret: Some("SECRET_1".into()),
            scopes: vec!["profile".into()],
        }),
        account_label: None,
    };
    let next_id = store
        .install("context7", Some(context7_id), with_secret)
        .unwrap();
    for changed in [None, Some("SECRET_2")] {
        let cred = Credential::Oauth {
            access_token: "ACCESS_2".into(),
            refresh_token: Some("REFRESH_2".into()),
            expires_at: None,
            issuer: "https://clerk.context7.com".into(),
            client_id: "client_1".into(),
            client_secret: changed.map(String::from),
            scopes: vec!["profile".into()],
        };
        assert_eq!(
            store.refresh("context7", next_id, cred),
            Err(PresetError::InvalidParams)
        );
    }
    let matching = Credential::Oauth {
        access_token: "ACCESS_2".into(),
        refresh_token: Some("REFRESH_2".into()),
        expires_at: None,
        issuer: "https://clerk.context7.com".into(),
        client_id: "client_1".into(),
        client_secret: Some("SECRET_1".into()),
        scopes: vec!["profile".into()],
    };
    store.refresh("context7", next_id, matching).unwrap();

    // A non-readonly preset carrying readOnly on disk fails validation.
    let mut bad = disk(&path);
    bad["installations"]["deepwiki"]["readOnly"] = json!(true);
    fs::write(&path, bad.to_string()).unwrap();
    assert_eq!(
        PresetStore::load(dir.path()).settings().preset_error,
        Some(PresetError::StoreInvalid)
    );
}
