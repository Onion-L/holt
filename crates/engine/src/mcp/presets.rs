use std::fmt;

use holt_rpc::mcp::{
    ConnectMcpPreset, InstallationView, PresetError, PresetMethod, PresetRepairHint, PresetStatus,
    PresetView,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::tool_name_is_legal;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Target {
    Https {
        url: &'static str,
        bearer: bool,
    },
    Loopback(&'static str),
    Local {
        command: &'static str,
        args: &'static [&'static str],
    },
}

pub(super) struct Preset {
    pub id: &'static str,
    pub display_name: &'static str,
    connections: &'static [(PresetMethod, Target)],
}

const GITHUB: Target = Target::Https {
    url: "https://api.githubcopilot.com/mcp/",
    bearer: true,
};
pub(super) const CONTEXT7_ISSUER: &str = "https://clerk.context7.com";
pub(super) const CONTEXT7_RESOURCE: &str = "https://mcp.context7.com/mcp/oauth";

pub(super) const CATALOG: &[Preset] = &[
    Preset {
        id: "github",
        display_name: "GitHub",
        connections: &[
            (PresetMethod::Device, GITHUB),
            (PresetMethod::Token, GITHUB),
        ],
    },
    Preset {
        id: "context7",
        display_name: "Context7",
        connections: &[
            (
                PresetMethod::Oauth,
                Target::Https {
                    url: CONTEXT7_RESOURCE,
                    bearer: true,
                },
            ),
            (
                PresetMethod::ApiKey,
                Target::Https {
                    url: "https://mcp.context7.com/mcp",
                    bearer: true,
                },
            ),
        ],
    },
    Preset {
        id: "deepwiki",
        display_name: "DeepWiki",
        connections: &[(
            PresetMethod::Direct,
            Target::Https {
                url: "https://mcp.deepwiki.com/mcp",
                bearer: false,
            },
        )],
    },
    Preset {
        id: "playwright",
        display_name: "Playwright",
        connections: &[(
            PresetMethod::Local,
            Target::Local {
                command: "npx",
                args: &["-y", "@playwright/mcp@0.0.87", "--isolated"],
            },
        )],
    },
    Preset {
        id: "figma",
        display_name: "Figma",
        connections: &[(
            PresetMethod::Desktop,
            Target::Loopback("http://127.0.0.1:3845/mcp"),
        )],
    },
];

pub(super) fn find(id: &str) -> Option<&'static Preset> {
    CATALOG.iter().find(|preset| preset.id == id)
}

impl Preset {
    pub(super) fn target(&self, method: PresetMethod) -> Option<Target> {
        self.connections
            .iter()
            .find(|(supported, _)| *supported == method)
            .map(|(_, target)| *target)
    }

    pub(super) fn view(&self, installed: Option<&Installation>, now: u64) -> PresetView {
        let auth_error = installed
            .filter(|record| record.expired(now) && !record.can_refresh())
            .map(|_| PresetError::AuthExpired);
        PresetView {
            id: self.id.into(),
            display_name: self.display_name.into(),
            methods: self.connections.iter().map(|(method, _)| *method).collect(),
            status: match installed {
                None => PresetStatus::Available,
                Some(_) if auth_error.is_some() => PresetStatus::NeedsAuth,
                Some(_) => PresetStatus::Installed,
            },
            auth_error,
            installation: installed.map(|record| InstallationView {
                installation_id: record.installation_id,
                method: record.method,
                enabled: record.enabled,
                disabled_tools: record.disabled_tools.clone(),
                account_label: record.account_label.clone(),
                tool_count: None,
                repair_hint: (self.id == "playwright")
                    .then_some(PresetRepairHint::InstallPlaywrightBrowser),
            }),
        }
    }
}

pub(super) fn valid_secret(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_graphic())
}

pub(super) fn resolve(request: &ConnectMcpPreset) -> Result<Target, PresetError> {
    let accepts_secret = matches!(request.method, PresetMethod::Token | PresetMethod::ApiKey);
    if accepts_secret != request.secret.is_some()
        || request
            .secret
            .as_deref()
            .is_some_and(|value| !valid_secret(value))
    {
        return Err(PresetError::InvalidParams);
    }
    find(&request.preset_id)
        .and_then(|preset| preset.target(request.method))
        .ok_or(PresetError::InvalidParams)
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub(super) enum Credential {
    Token {
        token: String,
    },
    ApiKey {
        api_key: String,
    },
    Device {
        access_token: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        expires_at: Option<u64>,
        scopes: Vec<String>,
    },
    Oauth {
        access_token: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        refresh_token: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        expires_at: Option<u64>,
        issuer: String,
        client_id: String,
        scopes: Vec<String>,
    },
}

impl fmt::Debug for Credential {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Credential([redacted])")
    }
}

pub(super) struct Candidate {
    pub method: PresetMethod,
    pub credential: Option<Credential>,
    pub account_label: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Installation {
    pub installation_id: Uuid,
    pub method: PresetMethod,
    pub enabled: bool,
    pub disabled_tools: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credential: Option<Credential>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_label: Option<String>,
}

impl Installation {
    pub(super) fn expired(&self, now: u64) -> bool {
        matches!(&self.credential, Some(
            Credential::Oauth { expires_at: Some(expiry), .. }
            | Credential::Device { expires_at: Some(expiry), .. }
        ) if *expiry <= now)
    }

    pub(super) fn can_refresh(&self) -> bool {
        matches!(
            &self.credential,
            Some(Credential::Oauth {
                refresh_token: Some(_),
                ..
            })
        )
    }

    pub(super) fn valid_for(&self, preset: &Preset) -> bool {
        if self.installation_id.is_nil()
            || preset.target(self.method).is_none()
            || !self
                .disabled_tools
                .iter()
                .all(|name| tool_name_is_legal(name))
            || self
                .account_label
                .as_ref()
                .is_some_and(|label| label.trim().is_empty() || label.contains(char::is_control))
        {
            return false;
        }
        match (self.method, &self.credential) {
            (PresetMethod::Direct | PresetMethod::Local | PresetMethod::Desktop, None) => {
                self.account_label.is_none()
            }
            (PresetMethod::Token, Some(Credential::Token { token })) => valid_secret(token),
            (PresetMethod::ApiKey, Some(Credential::ApiKey { api_key })) => valid_secret(api_key),
            (
                PresetMethod::Device,
                Some(Credential::Device {
                    access_token,
                    scopes,
                    ..
                }),
            ) => valid_secret(access_token) && scopes == &["repo"],
            (
                PresetMethod::Oauth,
                Some(Credential::Oauth {
                    access_token,
                    refresh_token,
                    issuer,
                    client_id,
                    scopes,
                    ..
                }),
            ) => {
                issuer == CONTEXT7_ISSUER
                    && super::config::valid_server_name(client_id)
                    && valid_secret(access_token)
                    && refresh_token.as_deref().is_none_or(valid_secret)
                    && scopes.iter().all(|scope| valid_secret(scope))
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use PresetMethod::*;

    #[test]
    fn catalog_pins_order_preference_and_every_target() {
        let github = Target::Https {
            url: "https://api.githubcopilot.com/mcp/",
            bearer: true,
        };
        let expected = [
            ("github", "GitHub", vec![(Device, github), (Token, github)]),
            (
                "context7",
                "Context7",
                vec![
                    (
                        Oauth,
                        Target::Https {
                            url: "https://mcp.context7.com/mcp/oauth",
                            bearer: true,
                        },
                    ),
                    (
                        ApiKey,
                        Target::Https {
                            url: "https://mcp.context7.com/mcp",
                            bearer: true,
                        },
                    ),
                ],
            ),
            (
                "deepwiki",
                "DeepWiki",
                vec![(
                    Direct,
                    Target::Https {
                        url: "https://mcp.deepwiki.com/mcp",
                        bearer: false,
                    },
                )],
            ),
            (
                "playwright",
                "Playwright",
                vec![(
                    Local,
                    Target::Local {
                        command: "npx",
                        args: &["-y", "@playwright/mcp@0.0.87", "--isolated"],
                    },
                )],
            ),
            (
                "figma",
                "Figma",
                vec![(Desktop, Target::Loopback("http://127.0.0.1:3845/mcp"))],
            ),
        ];
        assert_eq!(CATALOG.len(), expected.len());
        for (preset, (id, name, connections)) in CATALOG.iter().zip(expected) {
            assert!(crate::mcp::config::valid_server_name(preset.id));
            assert_eq!((preset.id, preset.display_name), (id, name));
            assert_eq!(preset.connections, connections);
            let view = preset.view(None, 0);
            assert_eq!(
                view.methods,
                connections.iter().map(|entry| entry.0).collect::<Vec<_>>()
            );
            for (method, target) in connections {
                let secret = matches!(method, Token | ApiKey).then(|| "KEY_MARKER".into());
                let request = ConnectMcpPreset {
                    preset_id: id.into(),
                    method,
                    secret,
                    expected_installation_id: None,
                };
                assert_eq!(resolve(&request), Ok(target));
            }
        }
    }

    #[test]
    fn unsupported_combinations_and_unexpected_secrets_are_rejected() {
        for (id, method, secret) in [
            ("unknown", Direct, None),
            ("github", ApiKey, Some("KEY")),
            ("context7", Token, Some("PAT")),
            ("github", Device, Some("KEY")),
            ("context7", Oauth, Some("KEY")),
            ("deepwiki", Direct, Some("KEY")),
            ("figma", Local, None),
            ("playwright", Desktop, None),
            ("context7", ApiKey, None),
            ("github", Token, Some("")),
            ("github", Token, Some("Bearer PAT")),
            ("github", Token, Some("PAT\r\nheader")),
        ] {
            let request = ConnectMcpPreset {
                preset_id: id.into(),
                method,
                secret: secret.map(String::from),
                expected_installation_id: None,
            };
            assert_eq!(resolve(&request), Err(PresetError::InvalidParams));
        }
    }
}
