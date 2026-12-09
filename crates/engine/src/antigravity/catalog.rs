//! Dynamic model discovery (tech-design §3.4, REQ-19/20/21).
//!
//! The account's live ACP session is the only source of truth for what
//! models exist: `session/new` answers with `configOptions`, among them
//! the model selector and the thinking selector. Nothing is hardcoded
//! from a version string or a vendor list — an account that offers
//! Claude shows Claude, one that offers only Gemini shows only Gemini.
//!
//! The discovered list lands in the instance record's `model_cache`
//! (task 04). A failed refresh marks that cache stale but keeps the
//! last good list; a saved model that vanished from the list fails
//! validation loudly instead of falling back to a default (REQ-21).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use holt_acp::schema::{SessionConfigKind, SessionConfigOption, SessionConfigOptionCategory};
use holt_proto::ReasoningLevel;

use super::profile;
use super::runtime::RuntimeLease;
use crate::agents::{AgentInstanceRecord, CachedModel};

/// What one discovery round learned, beyond the cacheable model list:
/// the config ids the session manager must address to switch model /
/// thinking on a live session, and what is currently selected.
#[derive(Debug, Clone)]
pub struct DiscoveredCatalog {
    pub models: Vec<CachedModel>,
    pub current_model: Option<String>,
    pub model_config_id: Option<String>,
    pub thinking_config_id: Option<String>,
    /// The session's currently selected thinking choice id, when the
    /// thinking selector has one.
    pub current_thinking: Option<String>,
}

/// Maps a runtime thinking-choice id to a Holt [`ReasoningLevel`].
/// Covers the vocabulary `agy --effort` documents (low…max) plus the
/// Holt ladder names; unknown ids return `None` and are carried as
/// display-only choices by the picker through `current_thinking`.
pub fn thinking_level_for(choice_id: &str) -> Option<ReasoningLevel> {
    Some(match choice_id.to_ascii_lowercase().as_str() {
        "minimal" => ReasoningLevel::Minimal,
        "low" => ReasoningLevel::Low,
        "medium" => ReasoningLevel::Medium,
        "high" => ReasoningLevel::High,
        "xhigh" | "extra-high" | "extra_high" => ReasoningLevel::XHigh,
        "max" => ReasoningLevel::Max,
        "ultra" => ReasoningLevel::Ultra,
        "ultracode" => ReasoningLevel::Ultracode,
        "ultrathink" => ReasoningLevel::Ultrathink,
        _ => return None,
    })
}

fn is_model_option(option: &SessionConfigOption) -> bool {
    matches!(option.category, Some(SessionConfigOptionCategory::Model))
        || option.id.0.as_ref() == "model"
        || option.name.to_ascii_lowercase().contains("model")
}

fn is_thinking_option(option: &SessionConfigOption) -> bool {
    matches!(
        option.category,
        Some(SessionConfigOptionCategory::ThoughtLevel)
    ) || [
        "thinking",
        "thoughtLevel",
        "thought_level",
        "reasoning",
        "effort",
    ]
    .contains(&option.id.0.as_ref())
        || option.name.to_ascii_lowercase().contains("thinking")
}

fn select_choices(option: &SessionConfigOption) -> Vec<(String, String)> {
    use holt_acp::schema::SessionConfigSelectOptions;
    match &option.kind {
        SessionConfigKind::Select(select) => match &select.options {
            SessionConfigSelectOptions::Ungrouped(options) => options
                .iter()
                .map(|o| (o.value.0.to_string(), o.name.clone()))
                .collect(),
            SessionConfigSelectOptions::Grouped(groups) => groups
                .iter()
                .flat_map(|g| g.options.iter())
                .map(|o| (o.value.0.to_string(), o.name.clone()))
                .collect(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

fn current_choice(option: &SessionConfigOption) -> Option<String> {
    match &option.kind {
        SessionConfigKind::Select(select) => Some(select.current_value.0.to_string()),
        SessionConfigKind::Boolean(boolean) => Some(boolean.current_value.to_string()),
        _ => None,
    }
}

/// Parses one `configOptions` list (from `session/new` or a later
/// `set_config_option` response) into the catalog view. Pure — the
/// session manager reuses it after every model switch, because the
/// thinking choices a model offers may change with the model.
pub fn parse_config_options(options: &[SessionConfigOption]) -> DiscoveredCatalog {
    let model_option = options.iter().find(|o| is_model_option(o));
    let thinking_option = options.iter().find(|o| is_thinking_option(o));

    let thinking_levels: Vec<ReasoningLevel> = thinking_option
        .map(|o| {
            select_choices(o)
                .iter()
                .filter_map(|(id, _)| thinking_level_for(id))
                .collect()
        })
        .unwrap_or_default();

    let models: Vec<CachedModel> = model_option
        .map(|o| {
            select_choices(o)
                .into_iter()
                .map(|(id, name)| CachedModel {
                    id,
                    name,
                    // Session-level thinking set (see module docs): the
                    // same choices attach to every model until a switch
                    // re-reads the options for the new model.
                    thinking_levels: thinking_levels.clone(),
                    supports_images: false,
                    context_window: None,
                })
                .collect()
        })
        .unwrap_or_default();

    DiscoveredCatalog {
        models,
        current_model: model_option.and_then(current_choice),
        model_config_id: model_option.map(|o| o.id.0.to_string()),
        thinking_config_id: thinking_option.map(|o| o.id.0.to_string()),
        current_thinking: thinking_option.and_then(current_choice),
    }
}

/// The choice id a thinking selector offers for `level`, if it offers
/// the level at all — the reverse of [`thinking_level_for`] used when
/// applying a target's reasoning to a live session.
pub fn choice_for_level(options: &[SessionConfigOption], level: ReasoningLevel) -> Option<String> {
    let thinking = options.iter().find(|o| is_thinking_option(o))?;
    select_choices(thinking)
        .into_iter()
        .find(|(id, _)| thinking_level_for(id) == Some(level))
        .map(|(id, _)| id)
}

/// Folds a discovery into the instance record's cache (the caller
/// persists via the store, keeping one writer per record).
pub fn apply_to_cache(record: &mut AgentInstanceRecord, discovered: DiscoveredCatalog) {
    record.model_cache = crate::agents::ModelCache {
        fetched_at: Some(chrono::Utc::now().timestamp()),
        models: discovered.models,
        stale: false,
    };
}

/// Validates a saved/picked model against the cached catalog. An empty
/// cache means discovery never succeeded (sign-in or refresh needed);
/// a missing model means the account stopped offering it — both are
/// named-repair errors, never a silent substitution (REQ-21).
pub fn validate_model<'a>(
    record: &'a AgentInstanceRecord,
    model_id: &str,
) -> Result<&'a CachedModel, String> {
    let cache = &record.model_cache;
    if cache.models.is_empty() {
        return Err(format!(
            "no model catalog for instance {} yet; sign in or refresh models first",
            record.name
        ));
    }
    cache
        .models
        .iter()
        .find(|m| m.id == model_id)
        .ok_or_else(|| {
            format!(
                "model {model_id} is no longer offered by instance {} ({}); pick another model",
                record.name,
                if cache.stale {
                    "catalog may be stale"
                } else {
                    "catalog current"
                }
            )
        })
}

/// The default thinking level for a freshly picked model: the
/// session's current choice when it maps, else the middle of the
/// model's offered ladder, else `None` (model has no thinking control).
pub fn default_thinking(
    discovered: &DiscoveredCatalog,
    model: &CachedModel,
) -> Option<ReasoningLevel> {
    if let Some(current) = &discovered.current_thinking
        && let Some(level) = thinking_level_for(current)
        && model.thinking_levels.contains(&level)
    {
        return Some(level);
    }
    let levels = &model.thinking_levels;
    (!levels.is_empty()).then(|| levels[levels.len() / 2])
}

/// Runs one discovery round: connect under the instance profile,
/// `session/new` in a scratch cwd (the profile dir, so a discovery
/// never creates project files), read `configOptions`, close, exit.
/// The injected handler denies everything — discovery runs no Turn.
pub async fn discover(
    lease: &RuntimeLease,
    env: &BTreeMap<String, String>,
    profile_dir: &Path,
) -> Result<DiscoveredCatalog, String> {
    let options = holt_acp::ConnectOptions::new(lease.path.clone(), profile_dir.to_path_buf())
        .args(profile::acp_args(profile_dir))
        .env(super::runtime::RuntimeLease::child_env(env.clone()))
        .startup_timeout(Duration::from_secs(20));
    let mut connection =
        holt_acp::AcpConnection::connect(options, Arc::new(holt_acp::permissions::DenyAllHandler))
            .await
            .map_err(|e| e.to_string())?;
    let init = connection
        .initialize(&holt_acp::InitializeOptions::default())
        .await
        .map_err(|e| e.to_string())?;
    let _ = init;
    let session = connection
        .session_new(holt_acp::SessionConfig {
            cwd: profile_dir.to_path_buf(),
            ..Default::default()
        })
        .await
        .map_err(|e| e.to_string())?;
    let discovered = parse_config_options(session.config_options.as_deref().unwrap_or(&[]));
    let _ = connection.session_close(&session.session_id).await;
    connection.shutdown().await;
    Ok(discovered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::{AgentKind, AuthConfig, ModelCache};
    use serde_json::json;

    fn option(
        id: &str,
        name: &str,
        category: Option<&str>,
        value: serde_json::Value,
    ) -> SessionConfigOption {
        let mut v = json!({
            "id": id,
            "name": name,
            "type": "select",
            "options": value["options"],
            "currentValue": value["currentValue"],
        });
        if let Some(category) = category {
            v["category"] = json!(category);
        }
        serde_json::from_value(v).expect("fixture parses as SessionConfigOption")
    }

    fn options() -> Vec<SessionConfigOption> {
        vec![
            option(
                "model",
                "Model",
                Some("model"),
                json!({
                    "options": [
                        {"value": "gemini-2.5-pro", "name": "Gemini 2.5 Pro"},
                        {"value": "claude-opus-4", "name": "Claude Opus 4"},
                    ],
                    "currentValue": "gemini-2.5-pro",
                }),
            ),
            option(
                "thinkingLevel",
                "Thinking level",
                Some("thought_level"),
                json!({
                    "options": [
                        {"value": "low", "name": "Low"},
                        {"value": "medium", "name": "Medium"},
                        {"value": "high", "name": "High"},
                        {"value": "xhigh", "name": "Extra high"},
                        {"value": "max", "name": "Max"},
                    ],
                    "currentValue": "high",
                }),
            ),
        ]
    }

    #[test]
    fn parses_models_and_thinking_from_config_options() {
        let discovered = parse_config_options(&options());
        assert_eq!(discovered.models.len(), 2);
        assert_eq!(discovered.models[1].id, "claude-opus-4");
        assert_eq!(discovered.models[1].name, "Claude Opus 4");
        assert_eq!(discovered.current_model.as_deref(), Some("gemini-2.5-pro"));
        assert_eq!(discovered.model_config_id.as_deref(), Some("model"));
        assert_eq!(discovered.current_thinking.as_deref(), Some("high"));
        // Session thinking set attaches to every model.
        assert_eq!(
            discovered.models[0].thinking_levels,
            vec![
                ReasoningLevel::Low,
                ReasoningLevel::Medium,
                ReasoningLevel::High,
                ReasoningLevel::XHigh,
                ReasoningLevel::Max,
            ]
        );
        assert_eq!(
            default_thinking(&discovered, &discovered.models[0]),
            Some(ReasoningLevel::High)
        );
    }

    #[test]
    fn model_option_is_found_without_category() {
        let discovered = parse_config_options(&[option(
            "modelId",
            "Model",
            None,
            json!({
                "options": [{"value": "m1", "name": "M1"}],
                "currentValue": "m1",
            }),
        )]);
        assert_eq!(discovered.models.len(), 1);
        assert!(discovered.thinking_config_id.is_none());
        assert!(discovered.models[0].thinking_levels.is_empty());
    }

    #[test]
    fn thinking_vocabulary_maps_and_unknowns_pass_through() {
        assert_eq!(thinking_level_for("low"), Some(ReasoningLevel::Low));
        assert_eq!(thinking_level_for("XHIGH"), Some(ReasoningLevel::XHigh));
        assert_eq!(thinking_level_for("max"), Some(ReasoningLevel::Max));
        assert_eq!(thinking_level_for("thinking"), None);
        assert_eq!(thinking_level_for(""), None);
    }

    fn record_with_cache() -> AgentInstanceRecord {
        let discovered = parse_config_options(&options());
        let mut record = AgentInstanceRecord {
            id: "i1".into(),
            kind: AgentKind::Antigravity,
            name: "Work".into(),
            enabled: true,
            auth: AuthConfig {
                method: "oauth-personal".into(),
                project: None,
                location: None,
            },
            binary_path_override: None,
            model_cache: ModelCache::default(),
            created_at: 0,
            updated_at: 0,
        };
        apply_to_cache(&mut record, discovered);
        record
    }

    #[test]
    fn validate_model_never_falls_back() {
        let record = record_with_cache();
        assert!(validate_model(&record, "claude-opus-4").is_ok());
        let gone = validate_model(&record, "gpt-removed").unwrap_err();
        assert!(
            gone.contains("gpt-removed") && gone.contains("pick another"),
            "{gone}"
        );

        let mut fresh = record_with_cache();
        fresh.model_cache = ModelCache::default();
        assert!(validate_model(&fresh, "claude-opus-4").is_err());
    }
}

#[cfg(test)]
mod fake_discover_tests {
    use super::*;
    use std::path::PathBuf;

    const FAKE: &str = r##"
import json, sys
def send(o):
    sys.stdout.write(json.dumps(o) + "\n"); sys.stdout.flush()
while True:
    line = sys.stdin.readline()
    if not line: sys.exit(0)
    msg = json.loads(line); m = msg.get("method"); mid = msg.get("id")
    if m == "initialize":
        send({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":1,"agentCapabilities":{},"authMethods":[],"agentInfo":{"name":"fake","version":"1.5.27"}}})
    elif m == "session/new":
        send({"jsonrpc":"2.0","id":mid,"result":{"sessionId":"s1","configOptions":[
            {"id":"model","name":"Model","category":"model","type":"select","currentValue":"gemini-x","options":[{"value":"gemini-x","name":"Gemini X"},{"value":"claude-y","name":"Claude Y"}]},
            {"id":"thinkingLevel","name":"Thinking","category":"thought_level","type":"select","currentValue":"medium","options":[{"value":"low","name":"Low"},{"value":"medium","name":"Medium"},{"value":"high","name":"High"}]}
        ]}})
    elif mid is not None:
        send({"jsonrpc":"2.0","id":mid,"result":{}})
"##;

    fn write_fake(dir: &Path) -> PathBuf {
        let script = dir.join("agy");
        std::fs::write(&script, format!("#!/usr/bin/env python3\n{FAKE}")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        script
    }

    #[tokio::test]
    async fn discover_reads_models_over_the_wire() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        let lease = crate::antigravity::runtime::RuntimeLease::for_test(write_fake(dir.path()));
        let env = std::env::vars().collect::<BTreeMap<String, String>>();
        let discovered = discover(&lease, &env, &profile).await.unwrap();
        assert_eq!(discovered.models.len(), 2);
        assert_eq!(discovered.models[1].id, "claude-y");
        assert_eq!(discovered.current_model.as_deref(), Some("gemini-x"));
        assert_eq!(
            discovered.models[0].thinking_levels,
            vec![
                ReasoningLevel::Low,
                ReasoningLevel::Medium,
                ReasoningLevel::High
            ]
        );
        assert_eq!(
            default_thinking(&discovered, &discovered.models[0]),
            Some(ReasoningLevel::Medium)
        );
    }
}
