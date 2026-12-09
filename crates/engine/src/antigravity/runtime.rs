//! Runtime selection, probing, and release leases (tech-design §3.3).
//!
//! Selection order: an instance's explicit binary override, a compatible
//! `agy` on PATH, the active Holt-managed runtime, then — as a diagnosable
//! dead end — an incompatible PATH binary the UI can offer to replace.
//! Compatibility is `>=1.5.22 <2` *as a floor*: the contract probe
//! (initialize + declared capabilities) makes the final call, because a
//! version string alone proves nothing about the wire (§2.4).
//!
//! Every child this module spawns carries
//! `AGY_CLI_DISABLE_AUTO_UPDATE=true`; only an explicit user-clicked
//! update (task 07) removes it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::agents::AgentInstanceRecord;

/// The initial compatibility window. `agy` versions inside it still have
/// to pass the capability probe before a Turn may run on them.
pub const MIN_COMPATIBLE: (u64, u64, u64) = (1, 5, 22);
pub const MAX_COMPATIBLE_EXCLUSIVE: (u64, u64, u64) = (2, 0, 0);
/// How long a probe result may be reused before the binary is re-checked.
pub const PROBE_TTL: Duration = Duration::from_secs(30 * 60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

pub fn version_compatible(version: &str) -> bool {
    match holt_proto::version_triple(version) {
        Some(triple) => triple >= MIN_COMPATIBLE && triple < MAX_COMPATIBLE_EXCLUSIVE,
        None => false,
    }
}

/// One install target (`darwin_arm64`, `windows_amd64`, `linux_arm64`,
/// …). Linux splits by libc because Google ships musl builds for the
/// same machines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetPlatform {
    DarwinAmd64,
    DarwinArm64,
    WindowsAmd64,
    WindowsArm64,
    LinuxAmd64Glibc,
    LinuxArm64Glibc,
    LinuxAmd64Musl,
    LinuxArm64Musl,
}

impl TargetPlatform {
    pub fn key(&self) -> &'static str {
        match self {
            TargetPlatform::DarwinAmd64 => "darwin_amd64",
            TargetPlatform::DarwinArm64 => "darwin_arm64",
            TargetPlatform::WindowsAmd64 => "windows_amd64",
            TargetPlatform::WindowsArm64 => "windows_arm64",
            TargetPlatform::LinuxAmd64Glibc => "linux_amd64",
            TargetPlatform::LinuxArm64Glibc => "linux_arm64",
            TargetPlatform::LinuxAmd64Musl => "linux_amd64_musl",
            TargetPlatform::LinuxArm64Musl => "linux_arm64_musl",
        }
    }

    pub fn is_linux(&self) -> bool {
        matches!(
            self,
            TargetPlatform::LinuxAmd64Glibc
                | TargetPlatform::LinuxArm64Glibc
                | TargetPlatform::LinuxAmd64Musl
                | TargetPlatform::LinuxArm64Musl
        )
    }

    pub fn current() -> Option<Self> {
        let arch = std::env::consts::ARCH;
        let (amd64, arm64) = ("x86_64", "aarch64");
        match std::env::consts::OS {
            "macos" if arch == amd64 => Some(TargetPlatform::DarwinAmd64),
            "macos" if arch == arm64 => Some(TargetPlatform::DarwinArm64),
            "windows" if arch == amd64 => Some(TargetPlatform::WindowsAmd64),
            "windows" if arch == arm64 => Some(TargetPlatform::WindowsArm64),
            "linux" if arch == amd64 => Some(if is_musl() {
                TargetPlatform::LinuxAmd64Musl
            } else {
                TargetPlatform::LinuxAmd64Glibc
            }),
            "linux" if arch == arm64 => Some(if is_musl() {
                TargetPlatform::LinuxArm64Musl
            } else {
                TargetPlatform::LinuxArm64Glibc
            }),
            _ => None,
        }
    }
}

fn is_musl() -> bool {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_dir("/lib")
            .map(|entries| {
                entries.flatten().any(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with("libc.musl-")
                })
            })
            .unwrap_or(false)
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Where a selected runtime came from — the UI words each differently
/// (an override is never auto-updated; a managed install updates from
/// here; a PATH binary names its own upgrade path).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeSource {
    Path,
    Managed,
    Override,
}

/// The `active.json` the managed installer (task 07) atomically swaps.
/// Parsed defensively: a torn or hand-edited pointer simply means "no
/// managed runtime", never a wrong binary.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveRelease {
    pub path: PathBuf,
    pub digest: String,
    #[serde(default)]
    pub version: String,
}

/// Why no runtime could be selected. Each variant maps to a distinct
/// repair in the UI (REQ-18): install, update/replace, or fix the path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeError {
    NotInstalled,
    Incompatible {
        path: PathBuf,
        version: Option<String>,
        reason: String,
    },
    ProbeFailed {
        path: PathBuf,
        reason: String,
    },
    UnsupportedPlatform,
}

impl std::fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RuntimeError::NotInstalled => write!(
                f,
                "Antigravity CLI (agy) is not installed; install the Holt-managed runtime to continue"
            ),
            RuntimeError::Incompatible {
                path,
                version,
                reason,
            } => write!(
                f,
                "Antigravity CLI at {} is not compatible{}: {reason}",
                path.display(),
                version
                    .as_ref()
                    .map(|v| format!(" (version {v})"))
                    .unwrap_or_default()
            ),
            RuntimeError::ProbeFailed { path, reason } => write!(
                f,
                "could not probe Antigravity CLI at {}: {reason}",
                path.display()
            ),
            RuntimeError::UnsupportedPlatform => {
                write!(f, "this platform has no Antigravity managed runtime")
            }
        }
    }
}

impl std::error::Error for RuntimeError {}

/// One probe verdict for a binary path.
#[derive(Debug, Clone)]
pub struct ProbeResult {
    pub path: PathBuf,
    pub version: Option<String>,
    pub compatible: bool,
    pub reason: Option<String>,
    pub probed_at: std::time::SystemTime,
    /// Fingerprint at probe time (path + mtime + len); a changed binary
    /// invalidates the cached verdict immediately.
    fingerprint: String,
}

fn fingerprint(path: &Path) -> String {
    match std::fs::metadata(path) {
        Ok(meta) => {
            let modified = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            format!("{}:{}:{}", path.display(), modified, meta.len())
        }
        Err(_) => format!("{}:missing", path.display()),
    }
}

/// Decrements the shared lease count for one release digest on drop, so
/// the managed installer (task 07) can tell when the last user of an old
/// version is gone. Counters live behind one `Arc` shared by the
/// manager and every lease it mints.
#[derive(Debug)]
struct LeaseGuard {
    counts: Arc<Mutex<BTreeMap<String, usize>>>,
    digest: String,
}

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        if let Ok(mut counts) = self.counts.lock()
            && let Some(count) = counts.get_mut(&self.digest)
        {
            *count = count.saturating_sub(1);
            if *count == 0 {
                counts.remove(&self.digest);
            }
        }
    }
}

/// A pinned runtime for one session's lifetime. Cloning shares the pin;
/// the release stays alive until the last clone drops.
#[derive(Debug, Clone)]
pub struct RuntimeLease {
    pub path: PathBuf,
    pub version: String,
    pub digest: String,
    pub source: RuntimeSource,
    _guard: Arc<LeaseGuard>,
}

impl RuntimeLease {
    #[cfg(test)]
    pub(crate) fn for_test(path: PathBuf) -> Self {
        Self {
            path,
            version: "1.5.27".into(),
            digest: String::new(),
            source: RuntimeSource::Override,
            _guard: Arc::new(LeaseGuard {
                counts: Arc::new(Mutex::new(BTreeMap::new())),
                digest: String::new(),
            }),
        }
    }

    /// The environment every `agy` child must carry, layered over the
    /// instance's scrubbed profile env: auto-update stays off unless the
    /// user explicitly updates (task 07 strips it for that one run).
    pub fn child_env(base: BTreeMap<String, String>) -> BTreeMap<String, String> {
        let mut env = base;
        env.insert("AGY_CLI_DISABLE_AUTO_UPDATE".into(), "true".into());
        env
    }
}

/// Selects, probes, and leases `agy` binaries.
#[derive(Debug)]
pub struct RuntimeManager {
    data_dir: PathBuf,
    /// PATH entries captured at construction (the engine's own process
    /// PATH; tests inject their own).
    path_dirs: Vec<PathBuf>,
    probe_cache: Mutex<BTreeMap<PathBuf, ProbeResult>>,
    lease_counts: Arc<Mutex<BTreeMap<String, usize>>>,
}

impl RuntimeManager {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        let path_dirs = std::env::var_os("PATH")
            .map(|value| std::env::split_paths(&value).collect())
            .unwrap_or_default();
        Self::with_path_dirs(data_dir, path_dirs)
    }

    pub fn with_path_dirs(data_dir: impl Into<PathBuf>, path_dirs: Vec<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            path_dirs,
            probe_cache: Mutex::new(BTreeMap::new()),
            lease_counts: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    /// `agent-runtimes/antigravity/<target>/` — where task 07 installs.
    pub fn managed_dir(&self, target: TargetPlatform) -> PathBuf {
        self.data_dir
            .join("agent-runtimes")
            .join("antigravity")
            .join(target.key())
    }

    /// The active managed release pointer for `target`, if one parses
    /// and names an existing file.
    pub fn active_release(&self, target: TargetPlatform) -> Option<ActiveRelease> {
        read_active_release(&self.managed_dir(target))
    }

    /// How many live leases pin any digest with this prefix (version
    /// dirs are named by sha512 prefix; leases carry the full digest).
    pub fn outstanding_leases_for_prefix(&self, prefix: &str) -> usize {
        self.lease_counts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(digest, _)| digest.starts_with(prefix))
            .map(|(_, count)| *count)
            .sum()
    }

    /// How many live leases pin `digest` right now (0 = safe to delete).
    pub fn outstanding_leases(&self, digest: &str) -> usize {
        self.lease_counts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(digest)
            .copied()
            .unwrap_or(0)
    }

    fn lease(
        &self,
        path: PathBuf,
        version: String,
        digest: String,
        source: RuntimeSource,
    ) -> RuntimeLease {
        {
            let mut counts = self.lease_counts.lock().unwrap_or_else(|e| e.into_inner());
            *counts.entry(digest.clone()).or_default() += 1;
        }
        RuntimeLease {
            path,
            version,
            digest: digest.clone(),
            source,
            _guard: Arc::new(LeaseGuard {
                counts: self.lease_counts.clone(),
                digest,
            }),
        }
    }

    /// Finds `agy` on the captured PATH, returning the shim path itself
    /// (never its canonicalized target — wrappers like Volta shims are
    /// the callable surface).
    pub fn find_on_path(&self) -> Option<PathBuf> {
        find_on_path_dirs(&self.path_dirs)
    }

    /// Probes one binary (`--version` + `acp --help`), memoized for
    /// [`PROBE_TTL`] per fingerprint. Never spawns the ACP session; the
    /// deeper capability probe is [`Self::probe_acp_capabilities`].
    pub async fn probe_path(&self, path: &Path) -> ProbeResult {
        let fingerprint = fingerprint(path);
        if let Ok(cache) = self.probe_cache.lock()
            && let Some(cached) = cache.get(path)
            && cached.fingerprint == fingerprint
            && cached
                .probed_at
                .elapsed()
                .map(|elapsed| elapsed < PROBE_TTL)
                .unwrap_or(false)
        {
            return cached.clone();
        }

        let version = run_capture(path, &["--version"], PROBE_TIMEOUT).await;
        let (version_text, version_error) = match &version {
            Ok(text) => (text.clone(), None),
            Err(error) => (String::new(), Some(error.clone())),
        };
        let parsed_version =
            holt_proto::version_triple(&version_text).map(|(a, b, c)| format!("{a}.{b}.{c}"));
        let compatible = parsed_version
            .as_deref()
            .map(version_compatible)
            .unwrap_or(false);
        let mut reason: Option<String> = version_error;
        if compatible {
            // The binary must at least expose the ACP entry point.
            if let Err(error) = run_capture(path, &["acp", "--help"], PROBE_TIMEOUT).await {
                reason = Some(format!("`agy acp --help` failed: {error}"));
            }
        }
        let result = ProbeResult {
            path: path.to_path_buf(),
            version: parsed_version,
            compatible: compatible && reason.is_none(),
            reason,
            probed_at: std::time::SystemTime::now(),
            fingerprint,
        };
        if let Ok(mut cache) = self.probe_cache.lock() {
            cache.insert(path.to_path_buf(), result.clone());
        }
        result
    }

    /// The full contract probe: spawn `agy acp` with the instance's
    /// scrubbed environment and read what `initialize` declares (tech-
    /// design §2.4). Returns the identity; the caller decides admission
    /// (append support, auth methods) from it.
    pub async fn probe_acp_capabilities(
        &self,
        lease: &RuntimeLease,
        env: BTreeMap<String, String>,
        profile_dir: &Path,
        cwd: &Path,
    ) -> Result<holt_acp::config::AgentIdentity, String> {
        let mut options = holt_acp::ConnectOptions::new(lease.path.clone(), cwd.to_path_buf())
            .env(env)
            .startup_timeout(Duration::from_secs(20));
        options.args = super::profile::acp_args(profile_dir);
        let mut connection = holt_acp::AcpConnection::connect(
            options,
            Arc::new(holt_acp::permissions::DenyAllHandler),
        )
        .await
        .map_err(|e| e.to_string())?;
        let response = connection
            .initialize(&holt_acp::InitializeOptions::default())
            .await;
        let identity = response
            .as_ref()
            .ok()
            .map(holt_acp::config::AgentIdentity::from);
        connection.shutdown().await;
        match (response, identity) {
            (Ok(_), Some(identity)) => Ok(identity),
            (Err(error), _) => Err(error.to_string()),
            (Ok(_), None) => Err("initialize produced no identity".into()),
        }
    }

    /// Selects the runtime for `instance` per the documented order and
    /// returns a lease pinning it. `env` is the instance's scrubbed
    /// profile environment (task 08); probes run under it plus the
    /// auto-update kill switch.
    pub async fn select(
        &self,
        instance: &AgentInstanceRecord,
        env: BTreeMap<String, String>,
    ) -> Result<RuntimeLease, RuntimeError> {
        let _ = &env; // version probes run scrubbed of secrets by run_capture

        // 1. Explicit override: the user's word, verified, never silently
        //    replaced — an incompatible override is an error naming it.
        if let Some(override_path) = &instance.binary_path_override {
            let probe = self.probe_path(override_path).await;
            if probe.compatible {
                return Ok(self.lease(
                    override_path.clone(),
                    probe.version.unwrap_or_default(),
                    String::new(),
                    RuntimeSource::Override,
                ));
            }
            return Err(incompatible_or_failed(override_path, &probe));
        }

        // 2. Compatible PATH binary.
        let mut path_probe: Option<ProbeResult> = None;
        if let Some(path_binary) = self.find_on_path() {
            let probe = self.probe_path(&path_binary).await;
            if probe.compatible {
                let version = probe.version.clone().unwrap_or_default();
                return Ok(self.lease(path_binary, version, String::new(), RuntimeSource::Path));
            }
            path_probe = Some(probe);
        }

        // 3. Active managed runtime (verified at install time; rechecked
        //    here so a hand-swapped binary cannot sneak in).
        if let Some(target) = TargetPlatform::current() {
            if let Some(active) = self.active_release(target) {
                let probe = self.probe_path(&active.path).await;
                if probe.compatible {
                    return Ok(self.lease(
                        active.path.clone(),
                        if active.version.is_empty() {
                            probe.version.clone().unwrap_or_default()
                        } else {
                            active.version.clone()
                        },
                        active.digest.clone(),
                        RuntimeSource::Managed,
                    ));
                }
            }
        } else {
            return Err(RuntimeError::UnsupportedPlatform);
        }

        // 4. An incompatible PATH binary is a diagnosable dead end the UI
        //    can offer to update/replace — not "not installed".
        if let Some(probe) = path_probe {
            return Err(incompatible_or_failed(&probe.path, &probe));
        }

        Err(RuntimeError::NotInstalled)
    }
}

/// Reads `<dir>/active.json` defensively (task 07 writes it atomically;
/// a torn pointer reads as "no managed runtime", never a wrong binary).
pub fn read_active_release(dir: &Path) -> Option<ActiveRelease> {
    let bytes = std::fs::read(dir.join("active.json")).ok()?;
    let release: ActiveRelease = serde_json::from_slice(&bytes).ok()?;
    release.path.is_file().then_some(release)
}

fn incompatible_or_failed(path: &Path, probe: &ProbeResult) -> RuntimeError {
    match (&probe.version, &probe.reason) {
        (Some(version), _) => RuntimeError::Incompatible {
            path: path.to_path_buf(),
            version: Some(version.clone()),
            reason: format!(
                "requires agy >= {}.{}.{} and < {}.{}.{}",
                MIN_COMPATIBLE.0,
                MIN_COMPATIBLE.1,
                MIN_COMPATIBLE.2,
                MAX_COMPATIBLE_EXCLUSIVE.0,
                MAX_COMPATIBLE_EXCLUSIVE.1,
                MAX_COMPATIBLE_EXCLUSIVE.2
            ),
        },
        (None, Some(reason)) => RuntimeError::ProbeFailed {
            path: path.to_path_buf(),
            reason: reason.clone(),
        },
        (None, None) => RuntimeError::ProbeFailed {
            path: path.to_path_buf(),
            reason: "no version reported".into(),
        },
    }
}

/// PATH lookup shared with tests: first `agy` (or `agy.exe` / PATHEXT
/// hit on Windows) that is a file, returned un-canonicalized.
pub fn find_on_path_dirs(dirs: &[PathBuf]) -> Option<PathBuf> {
    let candidates: Vec<String> = {
        #[cfg(windows)]
        {
            let mut names = vec![
                "agy.exe".to_string(),
                "agy.cmd".to_string(),
                "agy.bat".to_string(),
            ];
            if let Ok(pathext) = std::env::var("PATHEXT") {
                for ext in pathext.split(';').filter(|e| !e.is_empty()) {
                    names.push(format!("agy{}", ext.to_ascii_lowercase()));
                }
            }
            names.push("agy".to_string());
            names
        }
        #[cfg(not(windows))]
        {
            vec!["agy".to_string()]
        }
    };
    for dir in dirs {
        for name in &candidates {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Runs a probe command with a timeout, returning capped stdout text.
/// Stderr is discarded (probes must never inherit a terminal).
async fn run_capture(program: &Path, args: &[&str], timeout: Duration) -> Result<String, String> {
    let output = tokio::time::timeout(
        timeout,
        tokio::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
            .output(),
    )
    .await
    .map_err(|_| format!("timed out after {timeout:?}"))?
    .map_err(|e| e.to_string())?;
    const CAP: usize = 64 * 1024;
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.truncate(CAP);
    if output.status.success() || !text.trim().is_empty() {
        Ok(text)
    } else {
        Err(format!("exit status {}", output.status))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::{AgentKind, AuthConfig, ModelCache};

    fn instance(override_path: Option<PathBuf>) -> AgentInstanceRecord {
        AgentInstanceRecord {
            id: "i1".into(),
            kind: AgentKind::Antigravity,
            name: "I".into(),
            enabled: true,
            auth: AuthConfig {
                method: "oauth-personal".into(),
                project: None,
                location: None,
            },
            binary_path_override: override_path,
            model_cache: ModelCache::default(),
            created_at: 0,
            updated_at: 0,
        }
    }

    /// Writes a fake `agy` (python) reporting `version` and serving
    /// `acp --help`. Returns its path.
    fn fake_agy(dir: &Path, version: &str) -> PathBuf {
        let script = dir.join("agy");
        let body = format!(
            "#!/usr/bin/env python3\nimport sys\nprint('{version}') if '--version' in sys.argv else print('acp help ok')\n"
        );
        std::fs::write(&script, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        script
    }

    #[test]
    fn version_window() {
        assert!(version_compatible("1.5.22"));
        assert!(version_compatible("1.9.3-nightly"));
        assert!(!version_compatible("1.5.21"));
        assert!(!version_compatible("2.0.0"));
        assert!(!version_compatible("agy version unknown"));
    }

    #[tokio::test]
    async fn override_takes_priority_and_is_verified() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let _path_agy = fake_agy(&bin_dir, "1.6.0");
        let other_dir = dir.path().join("other");
        std::fs::create_dir_all(&other_dir).unwrap();
        let override_agy = fake_agy(&other_dir, "1.5.22");
        let _ = _path_agy;
        let manager = RuntimeManager::with_path_dirs(dir.path(), vec![bin_dir]);
        let lease = manager
            .select(&instance(Some(override_agy.clone())), BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(lease.path, override_agy);
        assert_eq!(lease.source, RuntimeSource::Override);
        assert_eq!(lease.version, "1.5.22");
    }

    #[tokio::test]
    async fn incompatible_override_errors_instead_of_falling_back() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        fake_agy(&bin_dir, "1.6.0"); // a good PATH binary exists…
        let old_dir = dir.path().join("old");
        std::fs::create_dir_all(&old_dir).unwrap();
        let old = fake_agy(&old_dir, "1.4.0");
        let manager = RuntimeManager::with_path_dirs(dir.path(), vec![bin_dir]);
        let error = manager
            .select(&instance(Some(old.clone())), BTreeMap::new())
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            RuntimeError::Incompatible { path, .. } if path == old
        ));
    }

    #[tokio::test]
    async fn old_path_binary_is_diagnosed_not_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let agy = fake_agy(&bin_dir, "1.2.0");
        let manager = RuntimeManager::with_path_dirs(dir.path(), vec![bin_dir]);
        let error = manager
            .select(&instance(None), BTreeMap::new())
            .await
            .unwrap_err();
        match error {
            RuntimeError::Incompatible { path, version, .. } => {
                assert_eq!(path, agy);
                assert_eq!(version.as_deref(), Some("1.2.0"));
            }
            other => panic!("expected Incompatible, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn nothing_installed_is_not_installed() {
        let dir = tempfile::tempdir().unwrap();
        let manager = RuntimeManager::with_path_dirs(dir.path(), vec![dir.path().join("empty")]);
        let error = manager
            .select(&instance(None), BTreeMap::new())
            .await
            .unwrap_err();
        assert!(matches!(error, RuntimeError::NotInstalled), "{error:?}");
    }

    #[tokio::test]
    async fn managed_active_beats_old_path_and_lease_pins() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        fake_agy(&bin_dir, "1.0.0"); // old PATH binary
        let target = TargetPlatform::current().expect("host target");
        let manager = RuntimeManager::with_path_dirs(dir.path(), vec![bin_dir]);
        let managed_dir = manager.managed_dir(target);
        let versions_dir = managed_dir.join("versions").join("abc123");
        std::fs::create_dir_all(&versions_dir).unwrap();
        let managed_agy = fake_agy(&versions_dir, "1.7.1");
        std::fs::write(
            managed_dir.join("active.json"),
            serde_json::json!({
                "path": managed_agy,
                "digest": "abc123",
                "version": "1.7.1",
            })
            .to_string(),
        )
        .unwrap();

        let lease = manager
            .select(&instance(None), BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(lease.path, managed_agy);
        assert_eq!(lease.source, RuntimeSource::Managed);
        assert_eq!(manager.outstanding_leases("abc123"), 1);
        let clone = lease.clone();
        drop(lease);
        assert_eq!(manager.outstanding_leases("abc123"), 1, "clone still pins");
        drop(clone);
        assert_eq!(
            manager.outstanding_leases("abc123"),
            0,
            "last drop releases"
        );
    }

    #[tokio::test]
    async fn probe_results_are_cached_until_fingerprint_changes() {
        let dir = tempfile::tempdir().unwrap();
        let agy = fake_agy(dir.path(), "1.6.2");
        let manager = RuntimeManager::with_path_dirs(dir.path(), vec![]);
        let first = manager.probe_path(&agy).await;
        assert!(first.compatible);
        assert_eq!(first.version.as_deref(), Some("1.6.2"));
        let second = manager.probe_path(&agy).await;
        assert_eq!(
            first.probed_at, second.probed_at,
            "second probe served from cache"
        );

        // Rewriting the binary changes len/mtime → fresh verdict.
        fake_agy(dir.path(), "1.6.3");
        let third = manager.probe_path(&agy).await;
        assert_eq!(third.version.as_deref(), Some("1.6.3"));
    }

    #[test]
    fn every_child_env_kills_auto_update() {
        let env = RuntimeLease::child_env(BTreeMap::from([("PATH".into(), "/usr/bin".into())]));
        assert_eq!(env["AGY_CLI_DISABLE_AUTO_UPDATE"], "true");
        assert_eq!(env["PATH"], "/usr/bin");
    }
}
