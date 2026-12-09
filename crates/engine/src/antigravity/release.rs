//! Managed Antigravity installs (tech-design §3.3): Google's official
//! per-platform manifests, streamed download with SHA-512 verification,
//! strict single-binary archive validation, side-by-side versioned
//! installs, and atomic `active.json` activation.
//!
//! The installer never executes Google's install script: downloading the
//! manifest and the artifact directly keeps one verifiable path for
//! install and update alike, and never mutates the user's shell config.
//! Every failure leaves the previously active release untouched
//! (REQ-18); the error variants distinguish network, disk, checksum,
//! archive, probe, and platform failures for the UI.

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures::TryStreamExt as _;
use sha2::{Digest as _, Sha512};
use tokio_util::sync::CancellationToken;

use super::runtime::{ActiveRelease, TargetPlatform};

/// Google's manifest service (the same one `install.sh` queries):
/// `GET {MANIFEST_BASE}/<platform>.json` → `{version, url, sha512}`.
pub const MANIFEST_BASE: &str =
    "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests";
/// The only host a manifest may point the downloader at.
pub const DOWNLOAD_HOST: &str = "storage.googleapis.com";
/// Required path prefix on that host for CLI artifacts.
pub const DOWNLOAD_PATH_PREFIX: &str = "/antigravity-public/antigravity-cli/";
/// Hard cap on a downloaded artifact (the real tarballs are ~10×
/// smaller; anything past this is not the CLI).
pub const MAX_ARTIFACT_BYTES: u64 = 512 * 1024 * 1024;
/// Free-disk floor checked before a download starts.
pub const MIN_FREE_BYTES: u64 = 600 * 1024 * 1024;

/// One platform's release manifest, as published.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseManifest {
    pub version: String,
    pub url: String,
    pub sha512: String,
}

impl ReleaseManifest {
    pub fn from_json(value: &serde_json::Value) -> Result<Self, ReleaseError> {
        let field = |key: &str| {
            value
                .get(key)
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ReleaseError::InvalidManifest(format!("missing `{key}`")))
        };
        let manifest = Self {
            version: field("version")?.to_string(),
            url: field("url")?.to_string(),
            sha512: field("sha512")?.to_string(),
        };
        manifest.validate()?;
        Ok(manifest)
    }

    /// The trust boundary: only the allowlisted host/prefix, and a
    /// well-formed SHA-512. A compromised or spoofed manifest must not
    /// be able to aim the downloader elsewhere.
    pub fn validate(&self) -> Result<(), ReleaseError> {
        let url = reqwest::Url::parse(&self.url)
            .map_err(|e| ReleaseError::InvalidManifest(format!("bad url: {e}")))?;
        if url.scheme() != "https" || url.host_str() != Some(DOWNLOAD_HOST) {
            return Err(ReleaseError::UntrustedUrl(self.url.clone()));
        }
        if !url.path().starts_with(DOWNLOAD_PATH_PREFIX) {
            return Err(ReleaseError::UntrustedUrl(self.url.clone()));
        }
        if self.sha512.len() != 128 || !self.sha512.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(ReleaseError::InvalidManifest(
                "sha512 must be 128 hex characters".into(),
            ));
        }
        Ok(())
    }

    /// Whether the tarball shape applies (POSIX targets) vs a bare
    /// Windows `.exe`.
    pub fn is_tarball(&self) -> bool {
        self.url
            .split('?')
            .next()
            .unwrap_or(&self.url)
            .ends_with(".tar.gz")
    }
}

/// Install stages the UI renders as real progress (never fake bars).
#[derive(Debug, Clone, PartialEq)]
pub enum InstallProgress {
    Downloading { received: u64, total: Option<u64> },
    Verifying,
    Extracting,
    Probing,
    Activating,
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseError {
    Network(String),
    InvalidManifest(String),
    UntrustedUrl(String),
    ChecksumMismatch { expected: String, actual: String },
    Archive(String),
    TooLarge { limit: u64 },
    InsufficientSpace { needed: u64, available: u64 },
    ProbeFailed(String),
    UnsupportedPlatform,
    Cancelled,
    Io(String),
}

impl std::fmt::Display for ReleaseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReleaseError::Network(m) => write!(f, "download failed: {m}"),
            ReleaseError::InvalidManifest(m) => write!(f, "release manifest invalid: {m}"),
            ReleaseError::UntrustedUrl(url) => {
                write!(f, "release URL is outside the allowlisted host: {url}")
            }
            ReleaseError::ChecksumMismatch { expected, actual } => write!(
                f,
                "checksum mismatch (expected {expected}, got {actual}); installation aborted"
            ),
            ReleaseError::Archive(m) => write!(f, "release archive rejected: {m}"),
            ReleaseError::TooLarge { limit } => {
                write!(f, "release artifact exceeds the {limit}-byte limit")
            }
            ReleaseError::InsufficientSpace { needed, available } => write!(
                f,
                "not enough disk space (need {needed} bytes, have {available})"
            ),
            ReleaseError::ProbeFailed(m) => {
                write!(f, "downloaded runtime failed verification: {m}")
            }
            ReleaseError::UnsupportedPlatform => {
                write!(f, "this platform has no managed Antigravity runtime")
            }
            ReleaseError::Cancelled => write!(f, "install cancelled"),
            ReleaseError::Io(m) => write!(f, "install I/O failed: {m}"),
        }
    }
}

impl std::error::Error for ReleaseError {}

type ReleaseResult<T> = Result<T, ReleaseError>;

fn io_err(e: std::io::Error) -> ReleaseError {
    ReleaseError::Io(e.to_string())
}

/// One installed (not necessarily active) managed version.
#[derive(Debug, Clone)]
pub struct InstalledRelease {
    pub digest: String,
    pub path: PathBuf,
    pub version: String,
}

/// The managed-install root: `<data_dir>/agent-runtimes/antigravity/`.
#[derive(Debug, Clone)]
pub struct ReleaseManager {
    base: PathBuf,
}

impl ReleaseManager {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            base: data_dir.join("agent-runtimes").join("antigravity"),
        }
    }

    pub fn target_dir(&self, target: TargetPlatform) -> PathBuf {
        self.base.join(target.key())
    }

    fn client() -> ReleaseResult<reqwest::Client> {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                // Redirects stay on the allowlisted host or the download
                // stops — a manifest cannot bounce us off Google's CDN.
                match attempt
                    .url()
                    .host_str()
                    .map(|h| h == DOWNLOAD_HOST)
                    .unwrap_or(false)
                {
                    true if attempt.previous().len() < 5 => attempt.follow(),
                    _ => attempt.error("redirect outside allowlisted host"),
                }
            }))
            .build()
            .map_err(|e| ReleaseError::Network(e.to_string()))
    }

    /// Fetches and validates one platform's manifest.
    pub async fn fetch_manifest(&self, target: TargetPlatform) -> ReleaseResult<ReleaseManifest> {
        let url = format!("{MANIFEST_BASE}/{}.json", target.key());
        let response = Self::client()?
            .get(&url)
            .send()
            .await
            .map_err(|e| ReleaseError::Network(e.to_string()))?;
        if !response.status().is_success() {
            return Err(ReleaseError::Network(format!(
                "manifest request failed with {}",
                response.status()
            )));
        }
        let manifest = response
            .json::<serde_json::Value>()
            .await
            .map_err(|e| ReleaseError::Network(e.to_string()))?;
        ReleaseManifest::from_json(&manifest)
    }

    /// `Some(manifest)` when it names a different (newer) version than
    /// the one currently active — the "update available" check. This
    /// never downloads; installing is a separate explicit step.
    pub async fn check_update(
        &self,
        target: TargetPlatform,
        active: Option<&ActiveRelease>,
    ) -> ReleaseResult<Option<ReleaseManifest>> {
        let manifest = self.fetch_manifest(target).await?;
        let newer = match active {
            None => true,
            Some(active) => match (
                holt_proto::version_triple(&manifest.version),
                holt_proto::version_triple(&active.version),
            ) {
                (Some(fresh), Some(current)) => fresh > current,
                _ => manifest.version != active.version,
            },
        };
        Ok(newer.then_some(manifest))
    }

    /// Full install/update: manifest → streamed download (SHA-512 on the
    /// fly, cancellable) → verify → extract into a versioned side-by-side
    /// dir → probe (`--version` in the compatibility window and
    /// `acp --help` runs) → atomic `active.json` swap. Any failure before
    /// activation leaves the previous active release serving.
    pub async fn install(
        &self,
        target: TargetPlatform,
        cancel: &CancellationToken,
        mut progress: impl FnMut(InstallProgress),
    ) -> ReleaseResult<ActiveRelease> {
        let manifest = self.fetch_manifest(target).await?;
        let dir = self.target_dir(target);
        std::fs::create_dir_all(dir.join("versions")).map_err(io_err)?;
        if free_space_bytes(&dir).is_none_or(|free| free < MIN_FREE_BYTES) {
            return Err(ReleaseError::InsufficientSpace {
                needed: MIN_FREE_BYTES,
                available: free_space_bytes(&dir).unwrap_or(0),
            });
        }

        let staging = dir.join(format!("staging-{}.bin", uuid::Uuid::new_v4()));
        let client = Self::client()?;
        let mut response = client
            .get(&manifest.url)
            .send()
            .await
            .map_err(|e| ReleaseError::Network(e.to_string()))?;
        if !response.status().is_success() {
            return Err(ReleaseError::Network(format!(
                "artifact request failed with {}",
                response.status()
            )));
        }
        let total = response.content_length();
        if total.is_some_and(|n| n > MAX_ARTIFACT_BYTES) {
            return Err(ReleaseError::TooLarge {
                limit: MAX_ARTIFACT_BYTES,
            });
        }
        let download = async {
            let mut file = tokio::fs::File::create(&staging).await.map_err(io_err)?;
            let mut hasher = Sha512::new();
            let mut received: u64 = 0;
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|e| ReleaseError::Network(e.to_string()))?
            {
                if cancel.is_cancelled() {
                    return Err(ReleaseError::Cancelled);
                }
                received += chunk.len() as u64;
                if received > MAX_ARTIFACT_BYTES {
                    return Err(ReleaseError::TooLarge {
                        limit: MAX_ARTIFACT_BYTES,
                    });
                }
                hasher.update(&chunk);
                tokio::io::AsyncWriteExt::write_all(&mut file, &chunk)
                    .await
                    .map_err(io_err)?;
                progress(InstallProgress::Downloading { received, total });
            }
            tokio::io::AsyncWriteExt::flush(&mut file)
                .await
                .map_err(io_err)?;
            Ok::<String, ReleaseError>(
                hasher
                    .finalize()
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect(),
            )
        }
        .await;
        let actual_sha = match download {
            Ok(sha) => sha,
            Err(error) => {
                let _ = std::fs::remove_file(&staging);
                return Err(error);
            }
        };

        progress(InstallProgress::Verifying);
        if actual_sha != manifest.sha512.to_ascii_lowercase() {
            let _ = std::fs::remove_file(&staging);
            return Err(ReleaseError::ChecksumMismatch {
                expected: manifest.sha512.clone(),
                actual: actual_sha,
            });
        }

        progress(InstallProgress::Extracting);
        let installed = install_from_file(&dir, &staging, &manifest, target);
        let _ = std::fs::remove_file(&staging);
        let release = installed?;

        progress(InstallProgress::Probing);
        probe_binary(&release.path).await?;

        progress(InstallProgress::Activating);
        activate(&dir, &release)?;
        #[cfg(unix)]
        {
            // Activated binaries are read-only: an update replaces the
            // pointer, never the file a running session may be executing.
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(&release.path, std::fs::Permissions::from_mode(0o555));
        }
        progress(InstallProgress::Done);
        Ok(release)
    }

    /// Every installed version dir under `<target>/versions/`.
    pub fn list_versions(&self, target: TargetPlatform) -> Vec<InstalledRelease> {
        let versions = self.target_dir(target).join("versions");
        let mut out = Vec::new();
        let Ok(entries) = std::fs::read_dir(&versions) else {
            return out;
        };
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let digest = entry.file_name().to_string_lossy().into_owned();
            let binary = binary_in(&dir, target);
            if binary.is_file() {
                out.push(InstalledRelease {
                    digest,
                    path: binary,
                    version: String::new(),
                });
            }
        }
        out
    }

    /// Deletes inactive version dirs whose digest no live lease pins.
    /// `in_use(digest)` is the runtime manager's outstanding-lease
    /// check (task 06); the active release is never a candidate.
    pub fn cleanup_inactive(
        &self,
        target: TargetPlatform,
        in_use: impl Fn(&str) -> bool,
    ) -> ReleaseResult<usize> {
        let dir = self.target_dir(target);
        let active_digest =
            crate::antigravity::runtime::read_active_release(&dir).map(|release| release.digest);
        let mut removed = 0;
        for release in self.list_versions(target) {
            // Version dirs are named by sha512 prefix; the lease digest
            // is the full sha512, so prefix-match both ways.
            let pinned = in_use(&release.digest)
                || active_digest
                    .as_ref()
                    .is_some_and(|active| active.starts_with(&release.digest));
            if pinned {
                continue;
            }
            if let Some(parent) = release.path.parent()
                && std::fs::remove_dir_all(parent).is_ok()
            {
                removed += 1;
            }
        }
        Ok(removed)
    }
}

fn binary_name(target: TargetPlatform) -> &'static str {
    match target {
        TargetPlatform::WindowsAmd64 | TargetPlatform::WindowsArm64 => "agy.exe",
        _ => "agy",
    }
}

fn binary_in(dir: &Path, target: TargetPlatform) -> PathBuf {
    dir.join(binary_name(target))
}

/// Extracts + lays down one artifact file into
/// `versions/<sha512-prefix>/` (the unit-testable core of `install`).
fn install_from_file(
    target_dir: &Path,
    artifact: &Path,
    manifest: &ReleaseManifest,
    target: TargetPlatform,
) -> ReleaseResult<ActiveRelease> {
    let bytes = std::fs::read(artifact).map_err(io_err)?;
    install_from_bytes(target_dir, &bytes, manifest, target)
}

/// Bytes → versioned binary. Windows artifacts are the bare `.exe`;
/// POSIX artifacts are `.tar.gz` holding exactly one regular file.
fn install_from_bytes(
    target_dir: &Path,
    artifact: &[u8],
    manifest: &ReleaseManifest,
    target: TargetPlatform,
) -> ReleaseResult<ActiveRelease> {
    let binary_bytes: Vec<u8> = if manifest.is_tarball() {
        extract_single_binary(artifact)?
    } else {
        artifact.to_vec()
    };
    if binary_bytes.is_empty() {
        return Err(ReleaseError::Archive("empty binary payload".into()));
    }
    let prefix: String = manifest.sha512.chars().take(16).collect();
    let version_dir = target_dir.join("versions").join(&prefix);
    std::fs::create_dir_all(&version_dir).map_err(io_err)?;
    let path = binary_in(&version_dir, target);
    // Write to a temp name then rename so a crash never leaves a
    // half-written binary at the final path.
    let temp = version_dir.join(format!(".agy.tmp-{}", uuid::Uuid::new_v4()));
    let write = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create(&temp)?;
        file.write_all(&binary_bytes)?;
        file.sync_all()?;
        drop(file);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o755))?;
        }
        std::fs::rename(&temp, &path)
    })();
    if write.is_err() {
        let _ = std::fs::remove_file(&temp);
        return Err(io_err(write.unwrap_err()));
    }
    Ok(ActiveRelease {
        path,
        digest: manifest.sha512.clone(),
        version: manifest.version.clone(),
    })
}

/// Strict tarball validation: exactly one regular file entry, no
/// absolute/`..` paths, no links, no extra entries — anything else is a
/// hostile or malformed archive and installation aborts.
fn extract_single_binary(artifact: &[u8]) -> ReleaseResult<Vec<u8>> {
    let decoder = flate2::read::GzDecoder::new(artifact);
    let mut archive = tar::Archive::new(decoder);
    let mut binary: Option<Vec<u8>> = None;
    for entry in archive
        .entries()
        .map_err(|e| ReleaseError::Archive(e.to_string()))?
    {
        let mut entry = entry.map_err(|e| ReleaseError::Archive(e.to_string()))?;
        let path = entry
            .path()
            .map_err(|e| ReleaseError::Archive(e.to_string()))?
            .into_owned();
        if path.is_absolute()
            || path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(ReleaseError::Archive(format!(
                "unsafe entry path {}",
                path.display()
            )));
        }
        if !entry.header().entry_type().is_file() {
            return Err(ReleaseError::Archive(format!(
                "non-file entry {}",
                path.display()
            )));
        }
        if binary.is_some() {
            return Err(ReleaseError::Archive(
                "archive holds more than one file".into(),
            ));
        }
        let mut bytes = Vec::new();
        entry
            .read_to_end(&mut bytes)
            .map_err(|e| ReleaseError::Archive(e.to_string()))?;
        if bytes.len() as u64 > MAX_ARTIFACT_BYTES {
            return Err(ReleaseError::Archive("extracted binary too large".into()));
        }
        binary = Some(bytes);
    }
    binary.ok_or_else(|| ReleaseError::Archive("archive holds no file".into()))
}

/// Atomic `active.json` swap (temp + rename in the target dir).
fn activate(target_dir: &Path, release: &ActiveRelease) -> ReleaseResult<()> {
    let bytes = serde_json::to_vec_pretty(release).map_err(|e| ReleaseError::Io(e.to_string()))?;
    let temp = target_dir.join(format!(".active.json.{}.tmp", uuid::Uuid::new_v4()));
    let write = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create(&temp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, target_dir.join("active.json"))
    })();
    if write.is_err() {
        let _ = std::fs::remove_file(&temp);
        return Err(io_err(write.unwrap_err()));
    }
    Ok(())
}

/// Post-install verification: `--version` inside the compatibility
/// window and `acp --help` executes. Deeper ACP capability probing is
/// the runtime manager's contract probe at selection time.
async fn probe_binary(path: &Path) -> ReleaseResult<String> {
    let run = |args: &'static [&'static str]| {
        let path = path.to_path_buf();
        async move {
            let output = tokio::time::timeout(
                Duration::from_secs(10),
                tokio::process::Command::new(&path)
                    .args(args)
                    .stdin(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
                    .output(),
            )
            .await
            .map_err(|_| "probe timed out".to_string())?
            .map_err(|e| e.to_string())?;
            Ok::<String, String>(String::from_utf8_lossy(&output.stdout).into_owned())
        }
    };
    let version_text = run(&["--version"])
        .await
        .map_err(ReleaseError::ProbeFailed)?;
    let version = holt_proto::version_triple(&version_text)
        .map(|(a, b, c)| format!("{a}.{b}.{c}"))
        .ok_or_else(|| {
            ReleaseError::ProbeFailed(format!("no version reported: {}", version_text.trim()))
        })?;
    if !super::runtime::version_compatible(&version) {
        return Err(ReleaseError::ProbeFailed(format!(
            "version {version} is outside the supported window"
        )));
    }
    run(&["acp", "--help"])
        .await
        .map_err(ReleaseError::ProbeFailed)?;
    Ok(version)
}

/// Free bytes on the filesystem holding `path` (best effort; `None`
/// when the platform query fails, which callers treat as unknown).
pub fn free_space_bytes(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        let c_path = std::ffi::CString::new(path.to_string_lossy().into_owned()).ok()?;
        let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        let rc = unsafe { libc::statvfs(c_path.as_ptr(), stat.as_mut_ptr()) };
        if rc != 0 {
            return None;
        }
        let stat = unsafe { stat.assume_init() };
        Some((stat.f_bavail as u64).checked_mul(stat.f_frsize as u64)?)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let wide: Vec<u16> = path
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let (mut free, mut total, mut total_free) = (0u64, 0u64, 0u64);
        let ok =
            unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, &mut total, &mut total_free) };
        (ok != 0).then_some(free)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest_for(bytes: &[u8]) -> ReleaseManifest {
        let mut hasher = Sha512::new();
        hasher.update(bytes);
        ReleaseManifest {
            version: "1.5.27".into(),
            url: "https://storage.googleapis.com/antigravity-public/antigravity-cli/1.5.27-x/darwin-arm/cli_mac_arm64.tar.gz".into(),
            sha512: hasher.finalize().iter().map(|b| format!("{b:02x}")).collect(),
        }
    }

    fn tar_gz(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        {
            let mut builder = tar::Builder::new(&mut encoder);
            for (name, bytes) in entries {
                let mut header = tar::Header::new_gnu();
                header.set_path(name).unwrap();
                header.set_size(bytes.len() as u64);
                header.set_entry_type(tar::EntryType::Regular);
                header.set_cksum();
                builder.append(&header, bytes.as_slice()).unwrap();
            }
            builder.finish().unwrap();
        }
        encoder.finish().unwrap()
    }

    fn fake_binary() -> Vec<u8> {
        b"#!/usr/bin/env python3\nimport sys\nprint('1.5.27') if '--version' in sys.argv else print('ok')\n".to_vec()
    }

    #[test]
    fn manifest_validation_enforces_the_trust_boundary() {
        let good = manifest_for(b"x");
        assert!(good.validate().is_ok());
        let mut evil_host = good.clone();
        evil_host.url = "https://evil.example/antigravity-public/antigravity-cli/x".into();
        assert!(matches!(
            evil_host.validate(),
            Err(ReleaseError::UntrustedUrl(_))
        ));
        let mut evil_path = good.clone();
        evil_path.url = "https://storage.googleapis.com/other-bucket/secret.tar.gz".into();
        assert!(matches!(
            evil_path.validate(),
            Err(ReleaseError::UntrustedUrl(_))
        ));
        let mut short_sha = good.clone();
        short_sha.sha512 = "abc".into();
        assert!(matches!(
            short_sha.validate(),
            Err(ReleaseError::InvalidManifest(_))
        ));
        // JSON shape the service publishes.
        let parsed = ReleaseManifest::from_json(&serde_json::json!({
            "version": "1.5.27",
            "url": good.url,
            "sha512": good.sha512,
        }))
        .unwrap();
        assert_eq!(parsed, good);
        assert!(ReleaseManifest::from_json(&serde_json::json!({"version": "1"})).is_err());
    }

    #[test]
    fn all_eight_targets_have_manifest_keys() {
        let targets = [
            TargetPlatform::DarwinAmd64,
            TargetPlatform::DarwinArm64,
            TargetPlatform::WindowsAmd64,
            TargetPlatform::WindowsArm64,
            TargetPlatform::LinuxAmd64Glibc,
            TargetPlatform::LinuxArm64Glibc,
            TargetPlatform::LinuxAmd64Musl,
            TargetPlatform::LinuxArm64Musl,
        ];
        let keys: Vec<&str> = targets.iter().map(|t| t.key()).collect();
        assert_eq!(keys.len(), 8);
        assert!(keys.contains(&"linux_amd64_musl"));
        assert!(keys.contains(&"windows_arm64"));
    }

    #[test]
    fn install_from_tarball_activates_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let target_dir = dir.path().join("darwin_arm64");
        std::fs::create_dir_all(target_dir.join("versions")).unwrap();
        let artifact = tar_gz(&[("antigravity", fake_binary())]);
        let manifest = manifest_for(&artifact);
        let release = install_from_bytes(
            &target_dir,
            &artifact,
            &manifest,
            TargetPlatform::DarwinArm64,
        )
        .unwrap();
        assert!(release.path.is_file());
        assert_eq!(release.version, "1.5.27");
        assert!(release.path.starts_with(target_dir.join("versions")));

        activate(&target_dir, &release).unwrap();
        let active =
            crate::antigravity::runtime::read_active_release(&target_dir).expect("active.json");
        assert_eq!(active.path, release.path);
        assert_eq!(active.digest, manifest.sha512);
        // No temp litter in the target dir.
        let litter: Vec<_> = std::fs::read_dir(&target_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with('.'))
            .collect();
        assert!(litter.is_empty(), "temp files cleaned: {litter:?}");
    }

    /// Hand-builds a one-entry tar.gz whose entry name the `tar` builder
    /// itself refuses to write (`../escape`), to prove the extractor's
    /// own validation catches it.
    fn tar_gz_raw_entry(name: &str, bytes: &[u8]) -> Vec<u8> {
        let mut header = [0u8; 512];
        header[..name.len()].copy_from_slice(name.as_bytes());
        let mut put_octal = |at: usize, len: usize, value: u64| {
            let text = format!("{value:0width$o}", width = len - 1);
            header[at..at + text.len()].copy_from_slice(text.as_bytes());
        };
        put_octal(100, 8, 0o755);
        put_octal(108, 8, 0);
        put_octal(116, 8, 0);
        put_octal(124, 12, bytes.len() as u64);
        put_octal(136, 12, 0);
        header[148..156].copy_from_slice(b"        ");
        header[156] = b'0';
        header[257..263].copy_from_slice(b"ustar\0");
        let checksum: u64 = header.iter().map(|&b| b as u64).sum();
        let text = format!("{checksum:06o}");
        header[148..148 + text.len()].copy_from_slice(text.as_bytes());
        let mut tar_bytes = header.to_vec();
        tar_bytes.extend_from_slice(bytes);
        while tar_bytes.len() % 512 != 0 {
            tar_bytes.push(0);
        }
        tar_bytes.extend_from_slice(&[0u8; 1024]);
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(&tar_bytes).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn hostile_archives_are_rejected() {
        // Path traversal entry.
        let evil = tar_gz_raw_entry("../escape", b"x");
        assert!(matches!(
            extract_single_binary(&evil),
            Err(ReleaseError::Archive(_))
        ));
        // Two files.
        let two = tar_gz(&[("antigravity", b"x".to_vec()), ("extra", b"y".to_vec())]);
        assert!(matches!(
            extract_single_binary(&two),
            Err(ReleaseError::Archive(_))
        ));
        // Empty archive.
        let empty = tar_gz(&[]);
        assert!(matches!(
            extract_single_binary(&empty),
            Err(ReleaseError::Archive(_))
        ));
        // Not gzip at all.
        assert!(matches!(
            extract_single_binary(b"definitely not a tarball"),
            Err(ReleaseError::Archive(_))
        ));
    }

    #[tokio::test]
    async fn probe_verifies_a_real_binary() {
        let dir = tempfile::tempdir().unwrap();
        let target_dir = dir.path().join("darwin_arm64");
        std::fs::create_dir_all(target_dir.join("versions")).unwrap();
        let artifact = tar_gz(&[("antigravity", fake_binary())]);
        let manifest = manifest_for(&artifact);
        let release = install_from_bytes(
            &target_dir,
            &artifact,
            &manifest,
            TargetPlatform::DarwinArm64,
        )
        .unwrap();
        assert_eq!(probe_binary(&release.path).await.unwrap(), "1.5.27");
    }

    #[test]
    fn cleanup_removes_only_unpinned_inactive_versions() {
        let dir = tempfile::tempdir().unwrap();
        let manager = ReleaseManager::new(dir.path());
        let target = TargetPlatform::DarwinArm64;
        let target_dir = manager.target_dir(target);
        // Two versions on disk; one active.
        let mk = |prefix: &str, sha: &str| {
            let version_dir = target_dir.join("versions").join(prefix);
            std::fs::create_dir_all(&version_dir).unwrap();
            let path = version_dir.join("agy");
            std::fs::write(&path, b"bin").unwrap();
            ActiveRelease {
                path,
                digest: sha.to_string(),
                version: "1.5.27".into(),
            }
        };
        let active = mk("aaaaaaaaaaaaaaaa", &"a".repeat(128));
        let _old = mk("bbbbbbbbbbbbbbbb", &"b".repeat(128));
        activate(&target_dir, &active).unwrap();

        // bbbb is leased (in use) → nothing removed.
        let removed = manager
            .cleanup_inactive(target, |digest| digest.starts_with("bbbb"))
            .unwrap();
        assert_eq!(removed, 0);
        assert!(target_dir.join("versions/bbbbbbbbbbbbbbbb").exists());
        // Unleased → old version goes, active stays.
        let removed = manager.cleanup_inactive(target, |_| false).unwrap();
        assert_eq!(removed, 1);
        assert!(!target_dir.join("versions/bbbbbbbbbbbbbbbb").exists());
        assert!(target_dir.join("versions/aaaaaaaaaaaaaaaa").exists());
    }

    #[test]
    fn free_space_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        assert!(free_space_bytes(dir.path()).is_some_and(|n| n > 0));
    }

    #[test]
    fn windows_artifact_is_the_bare_exe() {
        let dir = tempfile::tempdir().unwrap();
        let target_dir = dir.path().join("windows_amd64");
        std::fs::create_dir_all(target_dir.join("versions")).unwrap();
        let bytes = b"MZ fake exe".to_vec();
        let mut manifest = manifest_for(&bytes);
        manifest.url =
            "https://storage.googleapis.com/antigravity-public/antigravity-cli/1.5.27-x/windows-x64/cli_windows_x64.exe"
                .into();
        let release =
            install_from_bytes(&target_dir, &bytes, &manifest, TargetPlatform::WindowsAmd64)
                .unwrap();
        assert_eq!(release.path.extension().unwrap(), "exe");
        assert_eq!(std::fs::read(&release.path).unwrap(), bytes);
    }
}
