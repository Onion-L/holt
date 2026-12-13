use std::fmt;

use holt_rpc::mcp::{
    Category, ConnectMcpPreset, InstallationView, PresetError, PresetMethod, PresetRepairHint,
    PresetStatus, PresetView,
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
        env: &'static [(&'static str, &'static str)],
        node_min: (u8, u8),
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Auth {
    /// Allowed authorization server issuers; discovered issuers must match.
    /// Empty for Device Flow.
    pub issuers: &'static [&'static str],
    /// Protected resource metadata URL when not derivable from the resource.
    pub resource_metadata: Option<&'static str>,
    /// Scopes to request; empty lets the server decide. Device validates granted scopes against it.
    pub scopes: &'static [&'static str],
}

pub(super) struct Preset {
    pub id: &'static str,
    pub display_name: &'static str,
    pub category: Category,
    pub connections: &'static [(PresetMethod, Target)],
    pub auth: Option<Auth>,
    /// Query parameter appended when connecting in read-only mode (database presets only).
    pub read_only: Option<&'static str>,
    /// Documentation/dashboard URL where users create a key or token.
    pub key_url: Option<&'static str>,
    /// True for local presets whose tool calls may fail due to missing browser binaries.
    pub browser_hint: bool,
}

const GITHUB: Target = Target::Https {
    url: "https://api.githubcopilot.com/mcp/",
    bearer: true,
};
pub(super) const CONTEXT7_ISSUER: &str = "https://clerk.context7.com";
pub(super) const CONTEXT7_RESOURCE: &str = "https://mcp.context7.com/mcp/oauth";
pub(super) const CONTEXT7_RESOURCE_METADATA: &str =
    "https://mcp.context7.com/.well-known/oauth-protected-resource/mcp/oauth";

pub(super) const CATALOG: &[Preset] = &[
    Preset {
        id: "github",
        display_name: "GitHub",
        category: Category::Development,
        connections: &[
            (PresetMethod::Device, GITHUB),
            (PresetMethod::Token, GITHUB),
        ],
        auth: Some(Auth {
            issuers: &[],
            resource_metadata: None,
            scopes: &["repo"],
        }),
        read_only: None,
        key_url: Some("https://github.com/settings/personal-access-tokens/new"),
        browser_hint: false,
    },
    Preset {
        id: "playwright",
        display_name: "Playwright",
        category: Category::Development,
        connections: &[(
            PresetMethod::Local,
            Target::Local {
                command: "npx",
                args: &["-y", "@playwright/mcp@0.0.87", "--isolated"],
                env: &[],
                node_min: (20, 0),
            },
        )],
        auth: None,
        read_only: None,
        key_url: None,
        browser_hint: true,
    },
    Preset {
        id: "grep",
        display_name: "Grep",
        category: Category::Development,
        connections: &[(
            PresetMethod::Direct,
            Target::Https {
                url: "https://mcp.grep.app",
                bearer: false,
            },
        )],
        auth: None,
        read_only: None,
        key_url: None,
        browser_hint: false,
    },
    Preset {
        id: "chrome-devtools",
        display_name: "Chrome DevTools",
        category: Category::Development,
        connections: &[(
            PresetMethod::Local,
            Target::Local {
                command: "npx",
                args: &[
                    "-y",
                    "chrome-devtools-mcp@1.16.0",
                    "--no-usage-statistics",
                    "--no-performance-crux",
                ],
                env: &[("CHROME_DEVTOOLS_MCP_NO_UPDATE_CHECKS", "true")],
                node_min: (20, 19),
            },
        )],
        auth: None,
        read_only: None,
        key_url: None,
        browser_hint: true,
    },
    Preset {
        id: "postman",
        display_name: "Postman",
        category: Category::Development,
        connections: &[
            (
                PresetMethod::Oauth,
                Target::Https {
                    url: "https://mcp.postman.com/minimal",
                    bearer: true,
                },
            ),
            (
                PresetMethod::ApiKey,
                Target::Https {
                    url: "https://mcp.postman.com/minimal",
                    bearer: true,
                },
            ),
        ],
        auth: Some(Auth {
            issuers: &["https://mcp.postman.com"],
            resource_metadata: None,
            scopes: &[],
        }),
        read_only: None,
        key_url: Some("https://go.postman.co/settings/me/api-keys"),
        browser_hint: false,
    },
    Preset {
        id: "context7",
        display_name: "Context7",
        category: Category::Docs,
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
        auth: Some(Auth {
            issuers: &[CONTEXT7_ISSUER],
            resource_metadata: Some(CONTEXT7_RESOURCE_METADATA),
            scopes: &["profile", "email"],
        }),
        read_only: None,
        key_url: Some("https://context7.com/dashboard"),
        browser_hint: false,
    },
    Preset {
        id: "deepwiki",
        display_name: "DeepWiki",
        category: Category::Docs,
        connections: &[(
            PresetMethod::Direct,
            Target::Https {
                url: "https://mcp.deepwiki.com/mcp",
                bearer: false,
            },
        )],
        auth: None,
        read_only: None,
        key_url: None,
        browser_hint: false,
    },
    Preset {
        id: "openai-docs",
        display_name: "OpenAI Docs",
        category: Category::Docs,
        connections: &[(
            PresetMethod::Direct,
            Target::Https {
                url: "https://developers.openai.com/mcp",
                bearer: false,
            },
        )],
        auth: None,
        read_only: None,
        key_url: None,
        browser_hint: false,
    },
    Preset {
        id: "microsoft-learn",
        display_name: "Microsoft Learn",
        category: Category::Docs,
        connections: &[(
            PresetMethod::Direct,
            Target::Https {
                url: "https://learn.microsoft.com/api/mcp",
                bearer: false,
            },
        )],
        auth: None,
        read_only: None,
        key_url: None,
        browser_hint: false,
    },
    Preset {
        id: "aws-knowledge",
        display_name: "AWS Knowledge",
        category: Category::Docs,
        connections: &[(
            PresetMethod::Direct,
            Target::Https {
                url: "https://knowledge-mcp.global.api.aws",
                bearer: false,
            },
        )],
        auth: None,
        read_only: None,
        key_url: None,
        browser_hint: false,
    },
    Preset {
        id: "hugging-face",
        display_name: "Hugging Face",
        category: Category::Docs,
        connections: &[
            (
                PresetMethod::Oauth,
                Target::Https {
                    url: "https://huggingface.co/mcp?login",
                    bearer: true,
                },
            ),
            (
                PresetMethod::Token,
                Target::Https {
                    url: "https://huggingface.co/mcp",
                    bearer: true,
                },
            ),
        ],
        auth: Some(Auth {
            issuers: &["https://huggingface.co"],
            resource_metadata: Some(
                "https://huggingface.co/.well-known/oauth-protected-resource/mcp?login",
            ),
            scopes: &[],
        }),
        read_only: None,
        key_url: Some("https://huggingface.co/settings/tokens"),
        browser_hint: false,
    },
    Preset {
        id: "firecrawl",
        display_name: "Firecrawl",
        category: Category::Docs,
        connections: &[
            (
                PresetMethod::ApiKey,
                Target::Https {
                    url: "https://mcp.firecrawl.dev/v2/mcp",
                    bearer: true,
                },
            ),
            (
                PresetMethod::Oauth,
                Target::Https {
                    url: "https://mcp.firecrawl.dev/v2/mcp-oauth",
                    bearer: true,
                },
            ),
        ],
        auth: Some(Auth {
            issuers: &["https://www.firecrawl.dev"],
            resource_metadata: None,
            scopes: &["firecrawl:global"],
        }),
        read_only: None,
        key_url: Some("https://www.firecrawl.dev/app/api-keys"),
        browser_hint: false,
    },
    Preset {
        id: "supabase",
        display_name: "Supabase",
        category: Category::Database,
        connections: &[
            (
                PresetMethod::Oauth,
                Target::Https {
                    url: "https://mcp.supabase.com/mcp",
                    bearer: true,
                },
            ),
            (
                PresetMethod::Token,
                Target::Https {
                    url: "https://mcp.supabase.com/mcp",
                    bearer: true,
                },
            ),
        ],
        auth: Some(Auth {
            issuers: &["https://api.supabase.com"],
            resource_metadata: None,
            scopes: &[],
        }),
        read_only: Some("read_only=true"),
        key_url: Some("https://supabase.com/dashboard/account/tokens"),
        browser_hint: false,
    },
    Preset {
        id: "neon",
        display_name: "Neon",
        category: Category::Database,
        connections: &[
            (
                PresetMethod::Oauth,
                Target::Https {
                    url: "https://mcp.neon.tech/mcp",
                    bearer: true,
                },
            ),
            (
                PresetMethod::ApiKey,
                Target::Https {
                    url: "https://mcp.neon.tech/mcp",
                    bearer: true,
                },
            ),
        ],
        auth: Some(Auth {
            issuers: &["https://mcp.neon.tech"],
            resource_metadata: None,
            scopes: &[],
        }),
        read_only: Some("readonly=true"),
        key_url: Some("https://console.neon.tech/app/settings/api-keys"),
        browser_hint: false,
    },
    Preset {
        id: "sentry",
        display_name: "Sentry",
        category: Category::Deployment,
        connections: &[(
            PresetMethod::Oauth,
            Target::Https {
                url: "https://mcp.sentry.dev/mcp",
                bearer: true,
            },
        )],
        auth: Some(Auth {
            issuers: &["https://mcp.sentry.dev"],
            resource_metadata: None,
            scopes: &[],
        }),
        read_only: None,
        key_url: None,
        browser_hint: false,
    },
    Preset {
        id: "cloudflare",
        display_name: "Cloudflare",
        category: Category::Deployment,
        connections: &[
            (
                PresetMethod::Oauth,
                Target::Https {
                    url: "https://mcp.cloudflare.com/mcp",
                    bearer: true,
                },
            ),
            (
                PresetMethod::ApiKey,
                Target::Https {
                    url: "https://mcp.cloudflare.com/mcp",
                    bearer: true,
                },
            ),
        ],
        auth: Some(Auth {
            issuers: &["https://mcp.cloudflare.com"],
            resource_metadata: None,
            scopes: &[],
        }),
        read_only: None,
        key_url: Some("https://dash.cloudflare.com/profile/api-tokens"),
        browser_hint: false,
    },
    Preset {
        id: "figma",
        display_name: "Figma",
        category: Category::Collaboration,
        connections: &[(
            PresetMethod::Desktop,
            Target::Loopback("http://127.0.0.1:3845/mcp"),
        )],
        auth: None,
        read_only: None,
        key_url: None,
        browser_hint: false,
    },
    Preset {
        id: "linear",
        display_name: "Linear",
        category: Category::Collaboration,
        connections: &[
            (
                PresetMethod::Oauth,
                Target::Https {
                    url: "https://mcp.linear.app/mcp",
                    bearer: true,
                },
            ),
            (
                PresetMethod::ApiKey,
                Target::Https {
                    url: "https://mcp.linear.app/mcp",
                    bearer: true,
                },
            ),
        ],
        auth: Some(Auth {
            issuers: &["https://mcp.linear.app"],
            resource_metadata: None,
            scopes: &[],
        }),
        read_only: None,
        key_url: Some("https://linear.app/settings/account/security"),
        browser_hint: false,
    },
    Preset {
        id: "notion",
        display_name: "Notion",
        category: Category::Collaboration,
        connections: &[(
            PresetMethod::Oauth,
            Target::Https {
                url: "https://mcp.notion.com/mcp",
                bearer: true,
            },
        )],
        auth: Some(Auth {
            issuers: &["https://mcp.notion.com"],
            resource_metadata: None,
            scopes: &[],
        }),
        read_only: None,
        key_url: None,
        browser_hint: false,
    },
];

pub(super) fn find(id: &str) -> Option<&'static Preset> {
    CATALOG.iter().find(|preset| preset.id == id)
}

pub(super) fn browser_hint(preset_id: &str) -> Option<super::BrowserHint> {
    match preset_id {
        "playwright" => Some(super::BrowserHint {
            preset_id: "playwright",
            failed: super::playwright::browser_launch_failed,
            text: super::playwright::BROWSER_REPAIR,
        }),
        "chrome-devtools" => Some(super::BrowserHint {
            preset_id: "chrome-devtools",
            failed: super::chrome_devtools::launch_failed,
            text: super::chrome_devtools::REPAIR,
        }),
        _ => None,
    }
}

impl Target {
    fn endpoint(self) -> String {
        match self {
            Target::Https { url, .. } => url.into(),
            Target::Loopback(url) => url.into(),
            Target::Local { command, args, .. } => {
                let package = args
                    .iter()
                    .find(|arg| !arg.starts_with('-'))
                    .copied()
                    .unwrap_or_default();
                if package.is_empty() {
                    command.into()
                } else {
                    format!("{command} {package}")
                }
            }
        }
    }
}

fn issuer_host(issuer: &str) -> Option<String> {
    issuer
        .strip_prefix("https://")
        .map(|rest| rest.split(['/', '?']).next().unwrap_or(""))
        .filter(|host| !host.is_empty())
        .map(str::to_owned)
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
        let target = installed
            .and_then(|record| self.target(record.method))
            .or_else(|| self.connections.first().map(|(_, target)| *target));
        let endpoint = target.map(Target::endpoint).unwrap_or_default();
        let node_min = target.and_then(|target| match target {
            Target::Local {
                node_min: (major, minor),
                ..
            } => Some(format!("{major}.{minor}")),
            _ => None,
        });
        let auth_hosts = self
            .auth
            .map(|auth| {
                auth.issuers
                    .iter()
                    .filter_map(|issuer| issuer_host(issuer))
                    .collect()
            })
            .unwrap_or_default();
        PresetView {
            id: self.id.into(),
            display_name: self.display_name.into(),
            category: self.category,
            methods: self.connections.iter().map(|(method, _)| *method).collect(),
            endpoint,
            key_url: self.key_url.map(str::to_owned),
            auth_hosts,
            node_min,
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
                read_only: record.read_only,
                account_label: record.account_label.clone(),
                tool_count: None,
                repair_hint: self
                    .browser_hint
                    .then_some(PresetRepairHint::InstallBrowser),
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_secret: Option<String>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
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
            || self.read_only.is_some() != preset.read_only.is_some()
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
            ) => {
                let Some(auth) = &preset.auth else {
                    return false;
                };
                valid_secret(access_token)
                    && scopes.len() == auth.scopes.len()
                    && scopes
                        .iter()
                        .zip(auth.scopes)
                        .all(|(got, want)| got == want)
            }
            (
                PresetMethod::Oauth,
                Some(Credential::Oauth {
                    access_token,
                    refresh_token,
                    issuer,
                    client_id,
                    client_secret,
                    scopes,
                    ..
                }),
            ) => {
                let Some(auth) = &preset.auth else {
                    return false;
                };
                auth.issuers.contains(&issuer.as_str())
                    && super::config::valid_server_name(client_id)
                    && client_secret.as_deref().is_none_or(valid_secret)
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
    use std::collections::HashSet;

    fn category_rank(category: Category) -> usize {
        match category {
            Category::Development => 0,
            Category::Docs => 1,
            Category::Database => 2,
            Category::Deployment => 3,
            Category::Collaboration => 4,
        }
    }

    #[test]
    fn catalog_pins_order_preference_and_every_target() {
        let github = Target::Https {
            url: "https://api.githubcopilot.com/mcp/",
            bearer: true,
        };
        let expected = [
            (
                "github",
                "GitHub",
                Category::Development,
                vec![(Device, github), (Token, github)],
            ),
            (
                "playwright",
                "Playwright",
                Category::Development,
                vec![(
                    Local,
                    Target::Local {
                        command: "npx",
                        args: &["-y", "@playwright/mcp@0.0.87", "--isolated"],
                        env: &[],
                        node_min: (20, 0),
                    },
                )],
            ),
            (
                "grep",
                "Grep",
                Category::Development,
                vec![(
                    Direct,
                    Target::Https {
                        url: "https://mcp.grep.app",
                        bearer: false,
                    },
                )],
            ),
            (
                "chrome-devtools",
                "Chrome DevTools",
                Category::Development,
                vec![(
                    Local,
                    Target::Local {
                        command: "npx",
                        args: &[
                            "-y",
                            "chrome-devtools-mcp@1.16.0",
                            "--no-usage-statistics",
                            "--no-performance-crux",
                        ],
                        env: &[("CHROME_DEVTOOLS_MCP_NO_UPDATE_CHECKS", "true")],
                        node_min: (20, 19),
                    },
                )],
            ),
            (
                "postman",
                "Postman",
                Category::Development,
                vec![
                    (
                        Oauth,
                        Target::Https {
                            url: "https://mcp.postman.com/minimal",
                            bearer: true,
                        },
                    ),
                    (
                        ApiKey,
                        Target::Https {
                            url: "https://mcp.postman.com/minimal",
                            bearer: true,
                        },
                    ),
                ],
            ),
            (
                "context7",
                "Context7",
                Category::Docs,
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
                Category::Docs,
                vec![(
                    Direct,
                    Target::Https {
                        url: "https://mcp.deepwiki.com/mcp",
                        bearer: false,
                    },
                )],
            ),
            (
                "openai-docs",
                "OpenAI Docs",
                Category::Docs,
                vec![(
                    Direct,
                    Target::Https {
                        url: "https://developers.openai.com/mcp",
                        bearer: false,
                    },
                )],
            ),
            (
                "microsoft-learn",
                "Microsoft Learn",
                Category::Docs,
                vec![(
                    Direct,
                    Target::Https {
                        url: "https://learn.microsoft.com/api/mcp",
                        bearer: false,
                    },
                )],
            ),
            (
                "aws-knowledge",
                "AWS Knowledge",
                Category::Docs,
                vec![(
                    Direct,
                    Target::Https {
                        url: "https://knowledge-mcp.global.api.aws",
                        bearer: false,
                    },
                )],
            ),
            (
                "hugging-face",
                "Hugging Face",
                Category::Docs,
                vec![
                    (
                        Oauth,
                        Target::Https {
                            url: "https://huggingface.co/mcp?login",
                            bearer: true,
                        },
                    ),
                    (
                        Token,
                        Target::Https {
                            url: "https://huggingface.co/mcp",
                            bearer: true,
                        },
                    ),
                ],
            ),
            (
                "firecrawl",
                "Firecrawl",
                Category::Docs,
                vec![
                    (
                        ApiKey,
                        Target::Https {
                            url: "https://mcp.firecrawl.dev/v2/mcp",
                            bearer: true,
                        },
                    ),
                    (
                        Oauth,
                        Target::Https {
                            url: "https://mcp.firecrawl.dev/v2/mcp-oauth",
                            bearer: true,
                        },
                    ),
                ],
            ),
            (
                "supabase",
                "Supabase",
                Category::Database,
                vec![
                    (
                        Oauth,
                        Target::Https {
                            url: "https://mcp.supabase.com/mcp",
                            bearer: true,
                        },
                    ),
                    (
                        Token,
                        Target::Https {
                            url: "https://mcp.supabase.com/mcp",
                            bearer: true,
                        },
                    ),
                ],
            ),
            (
                "neon",
                "Neon",
                Category::Database,
                vec![
                    (
                        Oauth,
                        Target::Https {
                            url: "https://mcp.neon.tech/mcp",
                            bearer: true,
                        },
                    ),
                    (
                        ApiKey,
                        Target::Https {
                            url: "https://mcp.neon.tech/mcp",
                            bearer: true,
                        },
                    ),
                ],
            ),
            (
                "sentry",
                "Sentry",
                Category::Deployment,
                vec![(
                    Oauth,
                    Target::Https {
                        url: "https://mcp.sentry.dev/mcp",
                        bearer: true,
                    },
                )],
            ),
            (
                "cloudflare",
                "Cloudflare",
                Category::Deployment,
                vec![
                    (
                        Oauth,
                        Target::Https {
                            url: "https://mcp.cloudflare.com/mcp",
                            bearer: true,
                        },
                    ),
                    (
                        ApiKey,
                        Target::Https {
                            url: "https://mcp.cloudflare.com/mcp",
                            bearer: true,
                        },
                    ),
                ],
            ),
            (
                "figma",
                "Figma",
                Category::Collaboration,
                vec![(Desktop, Target::Loopback("http://127.0.0.1:3845/mcp"))],
            ),
            (
                "linear",
                "Linear",
                Category::Collaboration,
                vec![
                    (
                        Oauth,
                        Target::Https {
                            url: "https://mcp.linear.app/mcp",
                            bearer: true,
                        },
                    ),
                    (
                        ApiKey,
                        Target::Https {
                            url: "https://mcp.linear.app/mcp",
                            bearer: true,
                        },
                    ),
                ],
            ),
            (
                "notion",
                "Notion",
                Category::Collaboration,
                vec![(
                    Oauth,
                    Target::Https {
                        url: "https://mcp.notion.com/mcp",
                        bearer: true,
                    },
                )],
            ),
        ];
        assert_eq!(CATALOG.len(), 19);
        assert_eq!(CATALOG.len(), expected.len());
        let mut category_counts = [0usize; 5];
        let mut seen_ids = HashSet::new();
        let mut max_rank = 0;
        for (preset, (id, name, category, connections)) in CATALOG.iter().zip(expected) {
            assert!(seen_ids.insert(preset.id), "duplicate id {}", preset.id);
            assert!(crate::mcp::config::valid_server_name(preset.id));
            assert_eq!(
                (preset.id, preset.display_name, preset.category),
                (id, name, category)
            );
            let rank = category_rank(preset.category);
            category_counts[rank] += 1;
            assert!(rank >= max_rank, "{} out of category order", preset.id);
            max_rank = rank;
            assert_eq!(preset.connections, connections);
            if preset
                .connections
                .iter()
                .any(|(method, _)| matches!(method, Oauth | Device))
            {
                assert!(preset.auth.is_some(), "{} missing auth", preset.id);
            }
            if preset.browser_hint {
                assert!(
                    preset
                        .connections
                        .iter()
                        .all(|(_, target)| matches!(target, Target::Local { .. })),
                    "{} has browser_hint on non-Local target",
                    preset.id
                );
            }
            if preset.read_only.is_some() {
                assert_eq!(preset.category, Category::Database);
                assert!(
                    preset
                        .connections
                        .iter()
                        .all(|(_, target)| matches!(target, Target::Https { .. })),
                    "{} has read_only on non-Https target",
                    preset.id
                );
            }
            let view = preset.view(None, 0);
            assert_eq!(view.category, preset.category);
            assert_eq!(view.key_url.as_deref(), preset.key_url);
            assert_eq!(
                view.node_min.as_deref(),
                match id {
                    "playwright" => Some("20.0"),
                    "chrome-devtools" => Some("20.19"),
                    _ => None,
                }
            );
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
        assert_eq!(category_counts, [5, 7, 2, 2, 3]);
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
