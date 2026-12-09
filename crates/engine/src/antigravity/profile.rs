//! Per-instance profiles and child-environment construction
//! (tech-design §3.4).
//!
//! Every `agy` process for an instance runs with:
//! - its own `--gemini-dir` (OAuth tokens and native sessions live
//!   there, written by `agy` itself — Holt never reads them);
//! - a scrubbed environment: ambient Google/Antigravity variables from
//!   the user's shell are dropped wholesale, then only the variables
//!   this instance explicitly chose are injected;
//! - no imported Hooks, MCP configuration, or permission allow-rules —
//!   Holt supplies those through its own systems, never by reference.
//!
//! The API key for `gemini-api-key` instances arrives as a plain
//! parameter (revealed by the caller from the credential store); this
//! module never reads the secret store itself, so it cannot leak a key
//! into a log line here.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::agents::{AgentInstanceRecord, ensure_profile_dir, profile_dir};

/// Ambient variable families that must never leak from the user's shell
/// into an instance process: any of them naming a project, key, or
/// credential would silently cross accounts (REQ-11).
const SCRUBBED_PREFIXES: &[&str] = &[
    "GOOGLE_",
    "GEMINI_",
    "VERTEXAI_",
    "GCLOUD_",
    "CLOUDSDK_",
    "ANTIGRAVITY_",
    "AGY_",
];

/// Exact ambient names scrubbed regardless of family. `BROWSER` would
/// let the user's browser choice hijack login flows; `SSH_AUTH_SOCK`
/// belongs to the user's agent, not to a sandboxed profile.
const SCRUBBED_EXACT: &[&str] = &["BROWSER"];

/// Returns `base` minus every ambient Google/Antigravity variable.
pub fn scrubbed_env(base: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    base.iter()
        .filter(|(key, _)| {
            !SCRUBBED_EXACT.contains(&key.as_str())
                && !SCRUBBED_PREFIXES
                    .iter()
                    .any(|prefix| key.starts_with(prefix))
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// The instance's profile directory, created `0700` on POSIX.
pub fn prepare_profile(
    data_dir: &Path,
    instance: &AgentInstanceRecord,
) -> Result<PathBuf, crate::EngineError> {
    ensure_profile_dir(data_dir, &instance.id)
}

/// The profile directory without creating it (display/diagnostics).
pub fn instance_profile_dir(data_dir: &Path, instance_id: &str) -> PathBuf {
    profile_dir(data_dir, instance_id)
}

/// The `agy acp …` arguments that confine a process to its instance
/// profile. `--app-data-dir` is a fixed namespaced value so two
/// instances never share even the app-data subdir convention.
pub fn acp_args(profile: &Path) -> Vec<String> {
    vec![
        "acp".into(),
        "--gemini-dir".into(),
        profile.display().to_string(),
        "--app-data-dir".into(),
        "antigravity-acp".into(),
    ]
}

/// Builds the complete child environment for one instance process:
/// scrubbed base + profile confinement + only the chosen auth config.
///
/// `api_key` is required (and injected) only for `gemini-api-key`
/// instances; for OAuth/Vertex methods the caller passes `None` and any
/// ambient equivalent has already been scrubbed. Vertex/enterprise
/// project+location land under the standard Google variable names so
/// the runtime's own ADC/project resolution sees exactly this
/// instance's choice.
pub fn child_env(
    data_dir: &Path,
    instance: &AgentInstanceRecord,
    api_key: Option<&str>,
    base: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let profile = instance_profile_dir(data_dir, &instance.id);
    let mut env = scrubbed_env(base);
    env.insert("GEMINI_HOME".into(), profile.display().to_string());

    match instance.auth.method.as_str() {
        "gemini-api-key" => {
            if let Some(key) = api_key.filter(|k| !k.trim().is_empty()) {
                env.insert("GOOGLE_API_KEY".into(), key.to_string());
            }
        }
        "oauth-personal" | "oauth-business" => {
            // File-backed token storage in the profile is what keeps
            // two simultaneous personal logins from sharing a keyring
            // entry on platforms whose keychain is per-user (tech-
            // design §3.4; verified by the contract probe, task 36).
            env.insert("AGY_ACP_FORCE_FILE_STORAGE".into(), "1".into());
            inject_project_location(&mut env, instance);
        }
        "agent-platform" => {
            inject_project_location(&mut env, instance);
            env.insert("GOOGLE_GENAI_USE_VERTEXAI".into(), "true".into());
        }
        _ => {
            // A runtime-declared method this build does not know by
            // name: inject its declared project/location under the
            // standard names and nothing else. Secrets stay with the
            // runtime in the profile.
            inject_project_location(&mut env, instance);
        }
    }
    env
}

fn inject_project_location(env: &mut BTreeMap<String, String>, instance: &AgentInstanceRecord) {
    if let Some(project) = instance
        .auth
        .project
        .as_deref()
        .filter(|p| !p.trim().is_empty())
    {
        env.insert("GOOGLE_CLOUD_PROJECT".into(), project.to_string());
        env.insert("GCLOUD_PROJECT".into(), project.to_string());
        env.insert("VERTEXAI_PROJECT".into(), project.to_string());
    }
    if let Some(location) = instance
        .auth
        .location
        .as_deref()
        .filter(|l| !l.trim().is_empty())
    {
        env.insert("GOOGLE_CLOUD_LOCATION".into(), location.to_string());
        env.insert("VERTEXAI_LOCATION".into(), location.to_string());
    }
}

/// Removes an instance's profile directory tree (sign-out completion or
/// instance removal, task 09/19 — the engine calls this only after the
/// instance's processes have stopped). Missing is success.
pub fn remove_profile(data_dir: &Path, instance_id: &str) -> Result<(), crate::EngineError> {
    let dir = instance_profile_dir(data_dir, instance_id);
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::{AgentKind, AuthConfig, ModelCache};

    fn instance(id: &str, method: &str) -> AgentInstanceRecord {
        AgentInstanceRecord {
            id: id.into(),
            kind: AgentKind::Antigravity,
            name: id.into(),
            enabled: true,
            auth: AuthConfig {
                method: method.into(),
                project: None,
                location: None,
            },
            binary_path_override: None,
            model_cache: ModelCache::default(),
            created_at: 0,
            updated_at: 0,
        }
    }

    fn ambient() -> BTreeMap<String, String> {
        BTreeMap::from([
            ("PATH".into(), "/usr/bin".into()),
            ("HOME".into(), "/Users/x".into()),
            ("GOOGLE_API_KEY".into(), "ambient-key".into()),
            (
                "GOOGLE_APPLICATION_CREDENTIALS".into(),
                "/tmp/ambient.json".into(),
            ),
            ("GEMINI_HOME".into(), "/Users/x/.gemini".into()),
            ("VERTEXAI_PROJECT".into(), "ambient-project".into()),
            ("CLOUDSDK_CORE_PROJECT".into(), "ambient".into()),
            ("BROWSER".into(), "/usr/bin/firefox".into()),
            ("AGY_CLI_DISABLE_AUTO_UPDATE".into(), "false".into()),
        ])
    }

    #[test]
    fn ambient_credentials_are_scrubbed_wholesale() {
        let dir = tempfile::tempdir().unwrap();
        let env = child_env(
            dir.path(),
            &instance("personal", "oauth-personal"),
            None,
            &ambient(),
        );
        // Only the ordinary shell essentials survive.
        assert_eq!(env["PATH"], "/usr/bin");
        assert_eq!(env["HOME"], "/Users/x");
        for leaked in [
            "GOOGLE_APPLICATION_CREDENTIALS",
            "VERTEXAI_PROJECT",
            "CLOUDSDK_CORE_PROJECT",
            "BROWSER",
        ] {
            assert!(!env.contains_key(leaked), "{leaked} must be scrubbed");
        }
        // The ambient key is gone (no key for an OAuth instance)…
        assert!(!env.contains_key("GOOGLE_API_KEY"));
        // …and the profile's own GEMINI_HOME replaced the ambient one.
        assert_eq!(
            env["GEMINI_HOME"],
            instance_profile_dir(dir.path(), "personal")
                .display()
                .to_string()
        );
        assert_eq!(env["AGY_ACP_FORCE_FILE_STORAGE"], "1");
    }

    #[test]
    fn api_key_is_injected_only_for_api_key_instances() {
        let dir = tempfile::tempdir().unwrap();
        let env = child_env(
            dir.path(),
            &instance("keyed", "gemini-api-key"),
            Some("AIza-instance"),
            &ambient(),
        );
        assert_eq!(env["GOOGLE_API_KEY"], "AIza-instance");
        // Another instance never sees it.
        let other = child_env(
            dir.path(),
            &instance("other", "oauth-personal"),
            None,
            &ambient(),
        );
        assert!(!other.contains_key("GOOGLE_API_KEY"));
    }

    #[test]
    fn enterprise_project_and_location_are_injected() {
        let dir = tempfile::tempdir().unwrap();
        let mut inst = instance("work", "agent-platform");
        inst.auth.project = Some("corp-project".into());
        inst.auth.location = Some("us-east5".into());
        let env = child_env(dir.path(), &inst, None, &ambient());
        assert_eq!(env["GOOGLE_CLOUD_PROJECT"], "corp-project");
        assert_eq!(env["VERTEXAI_LOCATION"], "us-east5");
        assert_eq!(env["GOOGLE_GENAI_USE_VERTEXAI"], "true");
        // The ambient project never survives alongside.
        assert_ne!(env["VERTEXAI_PROJECT"], "ambient-project");
    }

    #[test]
    fn profiles_are_isolated_per_instance() {
        let dir = tempfile::tempdir().unwrap();
        let a = prepare_profile(dir.path(), &instance("a", "oauth-personal")).unwrap();
        let b = prepare_profile(dir.path(), &instance("b", "oauth-personal")).unwrap();
        assert_ne!(a, b);
        assert!(a.is_dir() && b.is_dir());
        // Removing one profile leaves the other intact.
        remove_profile(dir.path(), "a").unwrap();
        assert!(!a.exists());
        assert!(b.exists());
        // Removing twice is success.
        remove_profile(dir.path(), "a").unwrap();
    }

    #[test]
    fn acp_args_confine_the_process_to_its_profile() {
        let args = acp_args(Path::new("/data/agent-profiles/antigravity/abc"));
        assert_eq!(
            args,
            vec![
                "acp",
                "--gemini-dir",
                "/data/agent-profiles/antigravity/abc",
                "--app-data-dir",
                "antigravity-acp",
            ]
        );
    }
}
