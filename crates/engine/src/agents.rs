//! External Agent instance records (tech-design §3.1): one independently
//! configured Antigravity account per record, persisted as non-secret
//! metadata in `agent-instances.json` under the data dir.
//!
//! Boundaries that matter here:
//! - no OAuth token ever lands in this file (the runtime keeps its own
//!   credentials in the instance profile); an instance API key lives in
//!   the credential store under the `agent-instance/<id>` namespace,
//!   never beside provider keys;
//! - a file that fails to parse blocks only the external-Agent feature:
//!   the store loads with the error recorded, refuses to overwrite the
//!   unreadable file, and the Holt provider catalog keeps working
//!   (REQ-42);
//! - the file is written atomically at `0600` on POSIX.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use holt_proto::ReasoningLevel;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::EngineError;

pub const FILE_NAME: &str = "agent-instances.json";
/// Credential-store namespace for instance API keys — deliberately
/// disjoint from provider ids so a reveal/expiry can never cross over.
pub const SECRET_KEY_PREFIX: &str = "agent-instance/";

fn err(message: impl Into<String>) -> EngineError {
    EngineError::Other(message.into())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentKind {
    Antigravity,
}

impl AgentKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            AgentKind::Antigravity => "antigravity",
        }
    }
}

/// Non-secret auth configuration. `method` is the runtime-declared auth
/// method id (`oauth-personal`, `oauth-business`, `gemini-api-key`,
/// `agent-platform`, or whatever a future runtime declares) — the
/// engine never invents ids the runtime did not offer (tech-design
/// §3.4) and never stores the credential itself here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthConfig {
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
}

impl AuthConfig {
    /// Whether this method needs a GCP project to be usable at all. The
    /// known ids are checked; an unknown runtime-declared id is left to
    /// the runtime's own validation rather than guessed at.
    pub fn requires_project(&self) -> bool {
        matches!(self.method.as_str(), "agent-platform")
    }

    /// Whether this method needs a GCP location as well.
    pub fn requires_location(&self) -> bool {
        matches!(self.method.as_str(), "agent-platform" | "oauth-business")
    }

    pub fn validate(&self) -> Result<(), EngineError> {
        if self.method.trim().is_empty() {
            return Err(err("auth method is required"));
        }
        if self.requires_project() && self.project.as_deref().is_none_or(|p| p.trim().is_empty()) {
            return Err(err(format!(
                "auth method {} requires a GCP project",
                self.method
            )));
        }
        if self.requires_location() && self.location.as_deref().is_none_or(|l| l.trim().is_empty())
        {
            return Err(err(format!(
                "auth method {} requires a location",
                self.method
            )));
        }
        Ok(())
    }
}

/// One model the instance account actually offered at last refresh
/// (task 10 owns discovery; the record only caches the answer).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedModel {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub thinking_levels: Vec<ReasoningLevel>,
    #[serde(default)]
    pub supports_images: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
}

/// The last successful model discovery for an instance. `stale` marks a
/// refresh that failed after this snapshot — the list stays usable for
/// display but is not presented as freshly verified (REQ-21).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCache {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetched_at: Option<i64>,
    #[serde(default)]
    pub models: Vec<CachedModel>,
    #[serde(default)]
    pub stale: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentInstanceRecord {
    pub id: String,
    pub kind: AgentKind,
    pub name: String,
    pub enabled: bool,
    pub auth: AuthConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary_path_override: Option<PathBuf>,
    #[serde(default)]
    pub model_cache: ModelCache,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct AgentInstancesFile {
    /// The experimental-feature opt-in (REQ-02): external Agents stay
    /// completely out of the UI and admission until the user enables
    /// them here. Default `false` — every pre-existing install.
    #[serde(default)]
    experimental_enabled: bool,
    #[serde(default)]
    instances: BTreeMap<String, AgentInstanceRecord>,
}

/// The instance store. Plain data behind the engine's lock (the same
/// shape as the other engine-owned records); every mutation persists
/// atomically or not at all.
#[derive(Debug, Clone)]
pub struct AgentInstanceStore {
    path: PathBuf,
    file: AgentInstancesFile,
    /// Set when the on-disk file could not be parsed: external features
    /// refuse to run against this store, and `save` refuses to clobber
    /// the unreadable original.
    load_error: Option<String>,
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

impl AgentInstanceStore {
    pub fn path_in(data_dir: &Path) -> PathBuf {
        data_dir.join(FILE_NAME)
    }

    /// Strict load: a malformed file is an error the caller surfaces.
    pub fn load(data_dir: &Path) -> Result<Self, EngineError> {
        let path = Self::path_in(data_dir);
        match std::fs::read(&path) {
            Ok(bytes) => {
                let file: AgentInstancesFile = serde_json::from_slice(&bytes).map_err(|e| {
                    err(format!(
                        "agent instances file {} is malformed; fix or remove it manually: {e}",
                        path.display()
                    ))
                })?;
                Ok(Self {
                    path,
                    file,
                    load_error: None,
                })
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self {
                path,
                file: AgentInstancesFile::default(),
                load_error: None,
            }),
            Err(error) => Err(error.into()),
        }
    }

    /// Lenient load for engine assembly: a malformed file records its
    /// error on the store (external features stay disabled, the file
    /// stays untouched) instead of failing engine startup.
    pub fn load_lenient(data_dir: &Path) -> Self {
        match Self::load(data_dir) {
            Ok(store) => store,
            Err(error) => Self {
                path: Self::path_in(data_dir),
                file: AgentInstancesFile::default(),
                load_error: Some(error.to_string()),
            },
        }
    }

    /// The recorded parse failure, if any.
    pub fn load_error(&self) -> Option<&str> {
        self.load_error.as_deref()
    }

    /// Whether the user has explicitly enabled external Agents (REQ-02).
    pub fn experimental_enabled(&self) -> bool {
        self.file.experimental_enabled
    }

    pub fn set_experimental_enabled(&mut self, enabled: bool) -> Result<(), EngineError> {
        self.file.experimental_enabled = enabled;
        self.save()
    }

    /// Atomically persists the whole file (temp + rename, `0600` on
    /// POSIX). Refuses while `load_error` is set — never overwrite a
    /// file we could not read.
    pub fn save(&self) -> Result<(), EngineError> {
        if let Some(error) = &self.load_error {
            return Err(err(format!(
                "refusing to overwrite unreadable {} ({error}); fix or remove it manually",
                self.path.display()
            )));
        }
        let bytes = serde_json::to_vec_pretty(&self.file)
            .map_err(|e| err(format!("could not serialize agent instances: {e}")))?;
        persist_private(&self.path, &bytes)
    }

    /// Adds a new instance. The id is engine-generated (uuid) at the RPC
    /// layer; here it must be non-empty and unused.
    pub fn create(&mut self, mut record: AgentInstanceRecord) -> Result<(), EngineError> {
        if record.id.trim().is_empty() {
            return Err(err("instance id is required"));
        }
        if record.name.trim().is_empty() {
            return Err(err("instance name is required"));
        }
        record.auth.validate()?;
        if self.file.instances.contains_key(&record.id) {
            return Err(err(format!("instance {} already exists", record.id)));
        }
        let stamp = now();
        record.created_at = stamp;
        record.updated_at = stamp;
        let id = record.id.clone();
        self.file.instances.insert(id.clone(), record);
        match self.save() {
            Ok(()) => Ok(()),
            Err(error) => {
                self.file.instances.remove(&id);
                Err(error)
            }
        }
    }

    pub fn get(&self, id: &str) -> Option<&AgentInstanceRecord> {
        self.file.instances.get(id)
    }

    /// Applies `f` to a stored record and persists, stamping
    /// `updated_at`. Rolls the in-memory edit back if the save fails so
    /// memory never claims state the disk refused.
    pub fn update(
        &mut self,
        id: &str,
        f: impl FnOnce(&mut AgentInstanceRecord),
    ) -> Result<(), EngineError> {
        let previous = self
            .file
            .instances
            .get(id)
            .cloned()
            .ok_or_else(|| err(format!("unknown agent instance {id}")))?;
        let record = self.file.instances.get_mut(id).expect("checked above");
        f(record);
        record.updated_at = now();
        match self.save() {
            Ok(()) => Ok(()),
            Err(error) => {
                self.file.instances.insert(id.to_string(), previous);
                Err(error)
            }
        }
    }

    pub fn set_enabled(&mut self, id: &str, enabled: bool) -> Result<(), EngineError> {
        self.update(id, |record| record.enabled = enabled)
    }

    /// Removes the configuration only. The profile directory and any
    /// stored API key are separate stores with their own lifecycles
    /// (REQ-12): removing the record must not delete either implicitly —
    /// the RPC layer clears the secret explicitly (task 19).
    pub fn remove(&mut self, id: &str) -> Result<(), EngineError> {
        let previous = self
            .file
            .instances
            .remove(id)
            .ok_or_else(|| err(format!("unknown agent instance {id}")))?;
        match self.save() {
            Ok(()) => Ok(()),
            Err(error) => {
                self.file.instances.insert(id.to_string(), previous);
                Err(error)
            }
        }
    }

    /// All records, in id order (BTreeMap iteration).
    pub fn list(&self) -> Vec<&AgentInstanceRecord> {
        self.file.instances.values().collect()
    }

    /// Records that may run Turns: present, external-agents enabled by
    /// the user, and not disabled.
    pub fn enabled_instances(&self) -> Vec<&AgentInstanceRecord> {
        if !self.file.experimental_enabled {
            return Vec::new();
        }
        self.file
            .instances
            .values()
            .filter(|record| record.enabled)
            .collect()
    }

    /// Admission check for one id (REQ-07): the instance must exist, the
    /// feature must be enabled, and the instance must not be disabled.
    /// Returns the record the executor then leases runtime/profile for.
    pub fn validate_for_execution(&self, id: &str) -> Result<&AgentInstanceRecord, String> {
        if let Some(error) = &self.load_error {
            return Err(format!(
                "agent instances file is unreadable ({error}); external Agents are unavailable"
            ));
        }
        if !self.file.experimental_enabled {
            return Err(
                "external Agents are not enabled (Settings → Agents → Experimental)".into(),
            );
        }
        let record = self
            .file
            .instances
            .get(id)
            .ok_or_else(|| format!("unknown Antigravity instance {id}"))?;
        if !record.enabled {
            return Err(format!("Antigravity instance {} is disabled", record.name));
        }
        Ok(record)
    }

    /// Records a successful model discovery (clears `stale`).
    pub fn refresh_model_cache(
        &mut self,
        id: &str,
        models: Vec<CachedModel>,
    ) -> Result<(), EngineError> {
        self.update(id, |record| {
            record.model_cache = ModelCache {
                fetched_at: Some(now()),
                models,
                stale: false,
            };
        })
    }

    /// Marks the cached catalog stale after a failed refresh; the last
    /// successful list stays, labelled as possibly outdated (REQ-21).
    pub fn mark_model_cache_stale(&mut self, id: &str) -> Result<(), EngineError> {
        if self
            .get(id)
            .map(|r| r.model_cache.fetched_at)
            .unwrap_or(None)
            .is_none()
        {
            return Ok(());
        }
        self.update(id, |record| record.model_cache.stale = true)
    }
}

/// The credential-store key for an instance's API key.
pub fn secret_key(instance_id: &str) -> String {
    format!("{SECRET_KEY_PREFIX}{instance_id}")
}

/// Stores an instance API key in the shared credential store under its
/// isolated namespace. The key never enters `agent-instances.json`.
pub async fn store_api_key(
    credentials: &crate::credentials::HoltCredentialStore,
    instance_id: &str,
    key: &str,
) -> Result<(), EngineError> {
    credentials
        .save_key(&secret_key(instance_id), key)
        .await
        .map_err(|e| err(e.to_string()))
}

/// Clears an instance's stored API key (sign-out / instance removal).
pub async fn clear_api_key(
    credentials: &crate::credentials::HoltCredentialStore,
    instance_id: &str,
) -> Result<(), EngineError> {
    credentials
        .remove_key(&secret_key(instance_id))
        .await
        .map_err(|e| err(e.to_string()))
}

pub async fn reveal_api_key(
    credentials: &crate::credentials::HoltCredentialStore,
    instance_id: &str,
) -> Option<String> {
    credentials.reveal_key(&secret_key(instance_id)).await
}

/// The per-instance profile directory an `agy` process owns its OAuth
/// tokens and native state in: `agent-profiles/antigravity/<sha256(id)>/`.
/// Hashing the id keeps arbitrary ids path-safe without a reversible
/// name the user could collide by hand.
pub fn profile_dir(data_dir: &Path, instance_id: &str) -> PathBuf {
    let digest = Sha256::digest(instance_id.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    data_dir
        .join("agent-profiles")
        .join("antigravity")
        .join(hex)
}

/// Creates the profile root (and the `antigravity` parent) at `0700` on
/// POSIX — the directory holds OAuth tokens written by the runtime, so
/// it is never group/world readable.
pub fn ensure_profile_dir(data_dir: &Path, instance_id: &str) -> Result<PathBuf, EngineError> {
    let dir = profile_dir(data_dir, instance_id);
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        // The hashed leaf and its antigravity parent are Holt-private;
        // agent-profiles itself stays traversable bookkeeping.
        for path in [&dir, dir.parent().expect("profile parent")] {
            let mode = std::fs::metadata(path)?.permissions().mode();
            if mode & 0o077 != 0 {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
            }
        }
    }
    Ok(dir)
}

fn persist_private(path: &Path, bytes: &[u8]) -> Result<(), EngineError> {
    let parent = path
        .parent()
        .ok_or_else(|| err("agent instances path has no parent"))?;
    std::fs::create_dir_all(parent)?;
    let temp = parent.join(format!(".{FILE_NAME}.{}.tmp", uuid::Uuid::new_v4()));
    let write = (|| -> std::io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    })();
    if write.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    write.map_err(EngineError::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(id: &str) -> AgentInstanceRecord {
        AgentInstanceRecord {
            id: id.into(),
            kind: AgentKind::Antigravity,
            name: format!("Instance {id}"),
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
        }
    }

    #[test]
    fn create_list_disable_remove_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = AgentInstanceStore::load(dir.path()).unwrap();
        assert!(!store.experimental_enabled());
        store.create(record("a")).unwrap();
        store.create(record("b")).unwrap();
        assert!(store.create(record("a")).is_err(), "duplicate id rejected");

        let reloaded = AgentInstanceStore::load(dir.path()).unwrap();
        assert_eq!(reloaded.list().len(), 2);
        assert_eq!(reloaded.get("a").unwrap().name, "Instance a");

        let mut store = reloaded;
        store.set_enabled("a", false).unwrap();
        // Disabled records stay stored but never run.
        assert_eq!(store.enabled_instances().len(), 0, "feature still off");
        store.set_experimental_enabled(true).unwrap();
        let enabled = store.enabled_instances();
        assert_eq!(enabled.len(), 1);
        assert_eq!(enabled[0].id, "b");
        assert!(store.validate_for_execution("a").is_err());
        assert!(store.validate_for_execution("b").is_ok());
        assert!(store.validate_for_execution("nope").is_err());

        store.remove("b").unwrap();
        assert_eq!(store.list().len(), 1);
        assert!(store.remove("b").is_err());
    }

    #[test]
    fn file_is_private_and_never_contains_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = AgentInstanceStore::load(dir.path()).unwrap();
        let mut rec = record("work");
        rec.auth = AuthConfig {
            method: "gemini-api-key".into(),
            project: None,
            location: None,
        };
        store.create(rec).unwrap();
        let path = AgentInstanceStore::path_in(dir.path());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            !text.contains("AIza"),
            "no key material in the JSON: {text}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert_eq!(secret_key("work"), "agent-instance/work");
    }

    #[test]
    fn malformed_file_blocks_feature_but_survives_and_holt_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = AgentInstanceStore::path_in(dir.path());
        std::fs::write(&path, "not json at all").unwrap();
        assert!(AgentInstanceStore::load(dir.path()).is_err());

        let mut store = AgentInstanceStore::load_lenient(dir.path());
        assert!(store.load_error().is_some());
        assert!(store.validate_for_execution("anything").is_err());
        // Saving refuses to clobber the unreadable original.
        assert!(store.create(record("a")).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "not json at all");
        assert!(store.list().is_empty());
    }

    #[test]
    fn model_cache_refresh_and_stale_marking() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = AgentInstanceStore::load(dir.path()).unwrap();
        store.create(record("a")).unwrap();
        // Stale-marking before any fetch is a no-op, not a stamp.
        store.mark_model_cache_stale("a").unwrap();
        assert!(!store.get("a").unwrap().model_cache.stale);

        store
            .refresh_model_cache(
                "a",
                vec![CachedModel {
                    id: "gemini-x".into(),
                    name: "Gemini X".into(),
                    thinking_levels: vec![ReasoningLevel::High],
                    supports_images: true,
                    context_window: Some(1_000_000),
                }],
            )
            .unwrap();
        let cache = &store.get("a").unwrap().model_cache;
        assert!(cache.fetched_at.is_some());
        assert!(!cache.stale);
        assert_eq!(cache.models[0].thinking_levels, vec![ReasoningLevel::High]);

        store.mark_model_cache_stale("a").unwrap();
        let cache = &store.get("a").unwrap().model_cache;
        assert!(cache.stale);
        assert_eq!(
            cache.models.len(),
            1,
            "last good list survives a failed refresh"
        );
    }

    #[test]
    fn auth_validation_follows_method_requirements() {
        let personal = AuthConfig {
            method: "oauth-personal".into(),
            project: None,
            location: None,
        };
        assert!(personal.validate().is_ok());
        let platform = AuthConfig {
            method: "agent-platform".into(),
            project: None,
            location: None,
        };
        assert!(platform.validate().is_err());
        let platform = AuthConfig {
            method: "agent-platform".into(),
            project: Some("p".into()),
            location: Some("us-central1".into()),
        };
        assert!(platform.validate().is_ok());
        let business = AuthConfig {
            method: "oauth-business".into(),
            project: Some("p".into()),
            location: None,
        };
        assert!(business.validate().is_err(), "business needs a location");
        let blank = AuthConfig {
            method: " ".into(),
            project: None,
            location: None,
        };
        assert!(blank.validate().is_err());
    }

    #[test]
    fn profile_dirs_are_isolated_and_private() {
        let dir = tempfile::tempdir().unwrap();
        let a = ensure_profile_dir(dir.path(), "instance-a").unwrap();
        let b = ensure_profile_dir(dir.path(), "instance-b").unwrap();
        assert_ne!(a, b);
        assert!(a.starts_with(dir.path().join("agent-profiles").join("antigravity")));
        assert_eq!(a, profile_dir(dir.path(), "instance-a"), "stable per id");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(&a).unwrap().permissions().mode() & 0o077,
                0
            );
        }
    }

    #[tokio::test]
    async fn api_keys_live_in_the_isolated_credential_namespace() {
        let dir = tempfile::tempdir().unwrap();
        let credentials = crate::credentials::HoltCredentialStore::load(dir.path()).unwrap();
        store_api_key(&credentials, "work", "AIza-secret")
            .await
            .unwrap();
        assert_eq!(
            reveal_api_key(&credentials, "work").await.as_deref(),
            Some("AIza-secret")
        );
        // Not visible under any provider id.
        assert!(credentials.reveal_key("work").await.is_none());
        assert!(
            credentials
                .reveal_key("agent-instance/other")
                .await
                .is_none()
        );
    }
}
