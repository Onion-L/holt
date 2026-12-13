use std::fmt;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Category {
    Development,
    Docs,
    Database,
    Deployment,
    Collaboration,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PresetMethod {
    Device,
    Token,
    Oauth,
    ApiKey,
    Direct,
    Local,
    Desktop,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PresetStatus {
    Available,
    Installed,
    NeedsAuth,
    NameConflict,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PresetError {
    StoreUnreadable,
    StoreInvalid,
    StoreTooNew,
    ManualConfigInvalid,
    SaveFailed,
    RefreshSaveFailed,
    InvalidParams,
    StaleInstallation,
    NameConflict,
    Busy,
    Cancelled,
    MethodUnavailable,
    GithubAppUnavailable,
    AuthUnavailable,
    InvalidToolName,
    MissingRuntime,
    NodeTooOld,
    InvalidNodeVersion,
    NodeExecutionFailed,
    MissingNpx,
    NpxExecutionFailed,
    DesktopUnavailable,
    AuthDenied,
    AuthExpired,
    OrganizationRestricted,
    PermissionDenied,
    Timeout,
    NoTools,
    ConnectionFailed,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PresetSettings {
    pub presets: Vec<PresetView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preset_error: Option<PresetError>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PresetView {
    pub id: String,
    pub display_name: String,
    pub category: Category,
    pub methods: Vec<PresetMethod>,
    pub endpoint: String,
    #[serde(deserialize_with = "Option::deserialize")]
    pub key_url: Option<String>,
    pub auth_hosts: Vec<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub node_min: Option<String>,
    pub status: PresetStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_error: Option<PresetError>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installation: Option<InstallationView>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PresetRepairHint {
    InstallBrowser,
    CheckStorageAndReconnect,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallationView {
    pub installation_id: Uuid,
    pub method: PresetMethod,
    pub enabled: bool,
    pub disabled_tools: Vec<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub read_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repair_hint: Option<PresetRepairHint>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConnectMcpPreset {
    pub preset_id: String,
    pub method: PresetMethod,
    #[serde(deserialize_with = "Option::deserialize")]
    pub expected_installation_id: Option<Uuid>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "some"
    )]
    pub secret: Option<String>,
}

fn some<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    input: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(input).map(Some)
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateMcpPreset {
    pub preset_id: String,
    pub expected_installation_id: Uuid,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "some"
    )]
    pub enabled: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "some"
    )]
    pub disabled_tools: Option<Vec<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "some"
    )]
    pub read_only: Option<bool>,
}

impl fmt::Debug for ConnectMcpPreset {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ConnectMcpPreset")
            .field("preset_id", &self.preset_id)
            .field("method", &self.method)
            .field("expected_installation_id", &self.expected_installation_id)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(untagged, rename_all_fields = "camelCase", deny_unknown_fields)]
pub enum McpServerTarget {
    Manual {
        name: String,
    },
    Preset {
        preset_id: String,
        expected_installation_id: Uuid,
    },
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
#[serde(
    tag = "stage",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ConnectEvent {
    Checking,
    Authorizing {
        url: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        user_code: Option<String>,
        expires_at: u64,
    },
    Testing,
    Succeeded {
        tool_count: usize,
    },
    Failed {
        code: PresetError,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{from_value, json, to_value};

    #[test]
    fn partial_updates_omit_unspecified_fields_but_reject_null_and_unknown_fields() {
        let identity = Uuid::new_v4();
        for input in [
            json!({"presetId":"github","expectedInstallationId":identity,"enabled":false}),
            json!({"presetId":"github","expectedInstallationId":identity,"disabledTools":[]}),
            json!({"presetId":"supabase","expectedInstallationId":identity,"readOnly":false}),
        ] {
            let patch: UpdateMcpPreset = from_value(input.clone()).unwrap();
            assert_eq!(to_value(patch).unwrap(), input);
        }
        for key in ["enabled", "disabledTools", "readOnly", "credential", "name"] {
            let mut input = json!({"presetId":"github","expectedInstallationId":identity});
            input[key] = serde_json::Value::Null;
            assert!(from_value::<UpdateMcpPreset>(input).is_err());
        }
    }

    #[test]
    fn connect_requires_an_explicit_expectation_and_redacts_debug() {
        let mut input = json!({
            "presetId":"context7", "method":"apiKey", "secret":"SECRET_MARKER",
            "expectedInstallationId":null
        });
        let request: ConnectMcpPreset = from_value(input.clone()).unwrap();
        assert!(!format!("{request:?}").contains("SECRET_MARKER"));
        assert_eq!(to_value(request).unwrap(), input);
        input["expectedInstallationId"] = json!(Uuid::new_v4());
        let request: ConnectMcpPreset = from_value(input.clone()).unwrap();
        assert_eq!(to_value(request).unwrap(), input);
        input["url"] = json!("https://example.org");
        assert!(from_value::<ConnectMcpPreset>(input.clone()).is_err());
        input.as_object_mut().unwrap().remove("url");
        input
            .as_object_mut()
            .unwrap()
            .remove("expectedInstallationId");
        assert!(from_value::<ConnectMcpPreset>(input).is_err());
    }

    #[test]
    fn targets_are_exclusive_and_existing_presets_require_an_id() {
        let identity = Uuid::new_v4();
        for input in [
            json!({"name":"manual"}),
            json!({"presetId":"github", "expectedInstallationId":identity}),
        ] {
            let target: McpServerTarget = from_value(input.clone()).unwrap();
            assert_eq!(to_value(target).unwrap(), input);
        }
        for input in [
            json!({"name":"manual", "presetId":"github", "expectedInstallationId":identity}),
            json!({"presetId":"github"}),
            json!({"presetId":"github", "expectedInstallationId":null}),
            json!({"presetId":"github", "expectedInstallationId":"bad"}),
        ] {
            assert!(from_value::<McpServerTarget>(input).is_err());
        }
    }

    #[test]
    fn connect_frames_round_trip_only_public_fields() {
        for frame in [
            json!({"stage":"checking"}),
            json!({"stage":"authorizing", "url":"https://github.com/login/device", "userCode":"SHORT", "expiresAt":123}),
            json!({"stage":"testing"}),
            json!({"stage":"succeeded", "toolCount":3}),
            json!({"stage":"failed", "code":"authDenied"}),
        ] {
            let mut extra = frame.clone();
            extra["deviceCode"] = json!("POLL_MARKER");
            extra["token"] = json!("TOKEN_MARKER");
            let event: ConnectEvent = from_value(extra).unwrap();
            assert_eq!(to_value(event).unwrap(), frame);
        }
    }

    #[test]
    fn preset_view_requires_new_fields_without_defaults() {
        let valid = json!({
            "id": "context7",
            "displayName": "Context7",
            "category": "docs",
            "methods": ["oauth", "apiKey"],
            "endpoint": "https://mcp.context7.com/mcp/oauth",
            "keyUrl": "https://context7.com/dashboard",
            "authHosts": ["clerk.context7.com"],
            "nodeMin": null,
            "status": "available"
        });
        assert!(from_value::<PresetView>(valid.clone()).is_ok());
        for missing in ["category", "endpoint", "keyUrl", "authHosts", "nodeMin"] {
            let mut incomplete = valid.clone();
            incomplete.as_object_mut().unwrap().remove(missing);
            assert!(
                from_value::<PresetView>(incomplete).is_err(),
                "missing {missing} must fail deserialization"
            );
        }
        let installation = json!({
            "installationId": Uuid::new_v4(),
            "method": "oauth",
            "enabled": true,
            "disabledTools": [],
            "readOnly": null
        });
        assert!(from_value::<InstallationView>(installation.clone()).is_ok());
        let mut incomplete = installation;
        incomplete.as_object_mut().unwrap().remove("readOnly");
        assert!(
            from_value::<InstallationView>(incomplete).is_err(),
            "missing readOnly must fail deserialization"
        );
    }
}
