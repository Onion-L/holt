//! The agent's execution tools: the holt-core built-ins (read/write/edit/
//! bash) mounted onto the local machine — a [`LocalExecutionEnv`] satisfying
//! holt-core's `FileSystem + Shell` contract, and the assembly that hands each
//! harness tool the shared [`ExecutionToolContext`] its `execute` downcasts
//! for — plus holt's own content search (ADR-in-process-ripgrep-for-content-search) in [`grep`], directory
//! listing (ADR-plan-mode-is-an-independent-approval-checkpoint's read-only surface) in [`ls`], web fetch (ADR-web-tools-full-text-ungated-pluggable-search) in
//! [`web_fetch`], and web search behind the user-configured [`SearchBackend`]
//! (ADR-web-tools-full-text-ungated-pluggable-search) in [`web_search`] — plus the question card's `ask_user` tool
//! (ADR-ask-user-is-a-question-card) in [`ask_user`] and the Turn task list's `todo` tool
//! (issue #47) in [`todo`](mod@todo), main-chat Routine creation in [`schedule_routine`],
//! and the model's clock pull channel in [`current_time`].

pub(crate) mod ask_user;
pub(crate) mod background;
pub(crate) mod current_time;
mod grep;
mod ls;
pub(crate) mod model_setup;
mod read_chat;
pub(crate) mod schedule_routine;
pub(crate) mod submit_plan;
#[cfg(test)]
pub(crate) mod test_http;
pub(crate) mod todo;
mod web_fetch;
pub(crate) mod web_search;

use crate::checkpoints::RunningCall;
use crate::git::{CallStart, CheckpointFile, CheckpointSide, Git, WindowStart};
use crate::orchestration::writes::WriteGuard;
use crate::shell_env::agent_shell;
use crate::turn_changes::Attribution;
use std::{
    future::pending,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
};

use futures::future::BoxFuture;
use holt_core::agent::{
    harness::{
        tools::{
            bash::{BashToolOptions, create_bash_tool},
            edit::create_edit_tool,
            read::{ReadImageProcessorResult, ReadToolOptions, create_read_tool},
            tool_context::ExecutionToolContext,
            write::create_write_tool,
        },
        types::{
            AgentHarnessTool, AgentToolContext, CreateDirOptions, CreateTempFileOptions,
            ExecutionEnv, ExecutionError, ExecutionErrorCode, FileError, FileErrorCode, FileInfo,
            FileKind, FileSystem, ReadTextLinesOptions, RemoveOptions, Shell, ShellExecOptions,
            ShellExecResult, WriteContent,
        },
        utils::truncate::{DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES},
    },
    types::AgentTool,
};
use tokio::{
    io::AsyncReadExt,
    process::Command,
    time::{Duration, sleep},
};
use tokio_util::sync::CancellationToken;

/// Hard cap on captured command output, per stream; the bash tool applies
/// its own line/byte truncation on top, so this only guards our memory.
const EXEC_OUTPUT_CAP: u64 = 2 * 1024 * 1024;

/// The app identity web tools send as their User-Agent — one constant
/// across fetch and the search adapters.
pub(crate) const USER_AGENT: &str = concat!("holt/", env!("CARGO_PKG_VERSION"));

/// Trim `text` to at most `max_bytes`, never splitting a character:
/// the byte-envelope helper both web tools clamp their model-facing
/// output through. Returns the trimmed text and whether it was cut.
pub(crate) fn clamp_utf8(text: &str, max_bytes: usize) -> (&str, bool) {
    if text.len() <= max_bytes {
        return (text, false);
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], true)
}

/// The host filesystem and shell, rooted at the chat's working directory.
/// Blocking std filesystem calls run inline — the holt-core tools only issue
/// small reads/writes, and `exec` (the long-running case) is fully async.
/// Content search, the one long-running local operation that is not an env
/// method, runs its walk on `spawn_blocking` instead (see [`grep`]).
pub(crate) struct LocalExecutionEnv {
    cwd: String,
    /// The shell resolved once per environment — Git Bash ahead of the
    /// login-shell floor on Windows (see `shell_env::agent_shell`) —
    /// that every agent command runs under (see [`Shell::exec`]).
    shell: String,
    /// Where each running command's process group is recorded, so launch
    /// can kill one a hard kill orphaned (see [`crate::shell_groups`]).
    /// `None` records nothing.
    shell_groups: Option<std::path::PathBuf>,
}

impl LocalExecutionEnv {
    pub(crate) fn new(cwd: impl Into<String>) -> Self {
        let cwd = cwd.into();
        Self {
            // The env anchors every addressed path; canonicalize the anchor
            // itself so a symlinked cwd (macOS /tmp, a user-mounted alias)
            // doesn't make every write "traverse a symlink" under
            // `write_to_file`'s landing check. An unresolvable cwd (empty,
            // not yet created) keeps its spelling. The anchor then takes
            // the addressed spelling: Windows's canonicalize returns a
            // verbatim `\\?\C:\…` string, which unwraps and normalizes to
            // `C:/…`.
            cwd: Path::new(&cwd)
                .canonicalize()
                .ok()
                .map(strip_verbatim)
                .and_then(|path| path.to_str().map(str::to_owned))
                .map(|path| normalize_absolute(&path))
                .unwrap_or(cwd),
            shell: agent_shell(),
            shell_groups: None,
        }
    }

    /// Pin the shell this env runs commands through, replacing the user's
    /// login shell. `EngineConfig::exec_shell` carries the override here.
    fn with_exec_shell(mut self, shell: Option<String>) -> Self {
        if let Some(shell) = shell.filter(|shell| !shell.trim().is_empty()) {
            self.shell = shell;
        }
        self
    }

    #[cfg(all(test, unix))]
    fn with_shell(cwd: impl Into<String>, shell: impl Into<String>) -> Self {
        Self {
            cwd: cwd.into(),
            shell: shell.into(),
            shell_groups: None,
        }
    }
}

fn io_file_error(error: &std::io::Error, path: &str) -> FileError {
    use std::io::ErrorKind::*;
    let code = match error.kind() {
        NotFound => FileErrorCode::NotFound,
        PermissionDenied => FileErrorCode::PermissionDenied,
        _ => FileErrorCode::Unknown,
    };
    FileError::with_path(code, error.to_string(), path)
}

/// Lexically normalize an absolute path (`.`/`..` collapsed, no symlink
/// resolution, trailing slash stripped) — the "addressed path" shape the
/// contract asks for. One vocabulary on every platform: a Windows-shaped
/// root (drive, UNC, verbatim) takes `/` separators, its drive letter
/// uppercases (`C:/foo`), and a verbatim prefix (`\\?\C:\foo`) unwraps;
/// a UNC share keeps its `//server/share` root. `..` clamps at the root.
/// A backslash outside a Windows-shaped root is a filename character,
/// never a separator — a unix name keeps its own spelling.
fn normalize_absolute(path: &str) -> String {
    debug_assert!(
        path.starts_with('/') || has_windows_root(path),
        "addressed path must be absolute, got {path:?}"
    );
    let replaced;
    let mut path = if path.contains('\\') && has_windows_root(path) {
        replaced = path.replace('\\', "/");
        &replaced
    } else {
        path
    };
    // A Windows verbatim prefix unwraps first: `//?/C:/foo` stays a drive
    // path, `//?/UNC/server/share/foo` becomes the plain UNC spelling.
    let unwrapped;
    if let Some(rest) = path.strip_prefix("//?/") {
        if let Some(unc) = rest.strip_prefix("UNC/") {
            unwrapped = format!("//{unc}");
            path = &unwrapped;
        } else {
            path = rest;
        }
    }
    let (root, rest) = peel_root(path);
    let mut parts: Vec<&str> = Vec::new();
    for part in rest.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    let mut out = String::with_capacity(path.len());
    out.push_str(&root);
    for part in &parts {
        out.push('/');
        out.push_str(part);
    }
    match out.as_str() {
        // The unix root is an empty prefix — the parts join supplies the
        // leading `/`; with no parts it must be added.
        "" => out.push('/'),
        // A bare drive root spells `C:/`, never the drive-relative `C:`.
        _ if out.ends_with(':') => out.push('/'),
        _ => {}
    }
    out
}

/// Whether the spelling is rooted on Windows: a drive (`C:\`, `C:/`), a
/// UNC share (`\\server\share`, `//server/share`), or a verbatim path.
/// `\foo` alone is drive-RELATIVE — not rooted.
fn has_windows_root(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
        || path.starts_with(r"\\")
        || path.starts_with("//")
}

/// Split an absolute path into its root spelling and the rest below it:
/// a drive (`C:`, uppercased), a UNC share (`//server/share`), or the unix
/// root (an empty string — the rebuild's join supplies the leading `/`).
/// Input uses `/` separators already.
fn peel_root(path: &str) -> (String, &str) {
    let bytes = path.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return (path[..2].to_uppercase(), &path[2..]);
    }
    if let Some(unc) = path.strip_prefix("//") {
        // A UNC root names exactly server and share; a bare `//foo` has no
        // share and falls through to the unix root.
        let bytes = unc.as_bytes();
        let mut names = [""; 2];
        let mut found = 0;
        let mut index = 0;
        while found < 2 {
            while index < bytes.len() && bytes[index] == b'/' {
                index += 1;
            }
            let start = index;
            while index < bytes.len() && bytes[index] != b'/' {
                index += 1;
            }
            if start == index {
                break;
            }
            names[found] = &unc[start..index];
            found += 1;
        }
        if found == 2 {
            return (format!("//{}/{}", names[0], names[1]), &unc[index..]);
        }
    }
    (String::new(), path)
}

/// Drop the `\\?\` verbatim prefix Windows's canonicalize returns, so a
/// resolved path spells like a typed one and can be compared against it.
/// Other platforms return the path unchanged.
pub(crate) fn strip_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        let mut components = path.components();
        let Some(Component::Prefix(prefix)) = components.next() else {
            return path;
        };
        let mut out = match prefix.kind() {
            Prefix::VerbatimDisk(drive) => {
                PathBuf::from(format!("{}:\\", (drive as char).to_ascii_uppercase()))
            }
            Prefix::VerbatimUNC(server, share) => PathBuf::from(format!(
                r"\\{}\{}\",
                server.to_string_lossy(),
                share.to_string_lossy()
            )),
            _ => return path,
        };
        // The root component is folded into the fresh prefix spelling.
        for component in components {
            if let Component::RootDir = component {
                continue;
            }
            out.push(component.as_os_str());
        }
        out
    }
    #[cfg(not(windows))]
    {
        path
    }
}

/// The addressed spelling of a filesystem path: separators become `/` on
/// Windows, matching `normalize_absolute`'s vocabulary; elsewhere the
/// display spelling is unchanged.
pub(crate) fn addressed_spelling(path: &Path) -> String {
    let spelled = path.to_string_lossy().into_owned();
    if cfg!(windows) {
        spelled.replace('\\', "/")
    } else {
        spelled
    }
}

/// The one spelling every path handed to the UI uses: the canonical path
/// with Windows's verbatim prefix dropped and `/` separators, so string
/// matching on the consumer side (file tabs ↔ tree rows ↔ watch frames ↔
/// resolved identities) compares like with like. `canonicalize` output
/// must pass through here, never through `display()` alone.
pub(crate) fn addressed_canonical(path: &Path) -> String {
    addressed_spelling(&strip_verbatim(path.to_path_buf()))
}

/// Resolve a tool-call path argument against `cwd` (the env's "addressed
/// path" shape: lexical, no symlink resolution). Also used engine-side to
/// match read targets against the skill catalog.
pub(crate) fn to_absolute(cwd: &str, path: &str) -> String {
    let joined = if Path::new(path).is_absolute() {
        path.to_string()
    } else if cfg!(windows) {
        // `\foo` is drive-relative (not rooted), and unix-trained models
        // emit `/tmp/x` shapes — both join the cwd, which keeps them inside
        // the workspace fence.
        format!("{cwd}/{}", path.trim_start_matches(['/', '\\']))
    } else {
        format!("{cwd}/{path}")
    };
    normalize_absolute(&joined)
}

fn path_kind(metadata: &std::fs::Metadata) -> FileKind {
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        FileKind::Symlink
    } else if file_type.is_dir() {
        FileKind::Directory
    } else {
        FileKind::File
    }
}

fn entry_info(path: &Path, metadata: std::fs::Metadata) -> FileInfo {
    let mtime_ms = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as f64)
        .unwrap_or(0.0);
    FileInfo {
        name: path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        path: addressed_spelling(path),
        kind: path_kind(&metadata),
        size: metadata.len(),
        mtime_ms,
    }
}

/// Where `path` will actually land: canonicalize the deepest existing
/// ancestor and re-attach the not-yet-existing tail. Differs from the
/// addressed (lexical) spelling exactly when some existing component —
/// leaf or intermediate — is a symlink.
pub(crate) fn resolve_landing(path: &Path) -> std::io::Result<PathBuf> {
    let mut missing: Vec<&std::ffi::OsStr> = Vec::new();
    let mut cursor = path;
    loop {
        match cursor.canonicalize() {
            Ok(canonical) => {
                let mut resolved = canonical;
                for name in missing.iter().rev() {
                    resolved.push(name);
                }
                return Ok(resolved);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match (cursor.file_name(), cursor.parent()) {
                    (Some(name), Some(parent)) => {
                        missing.push(name);
                        cursor = parent;
                    }
                    _ => return Err(error),
                }
            }
            Err(error) => return Err(error),
        }
    }
}

fn write_to_file(
    root: &Path,
    path: &str,
    content: &WriteContent,
    append: bool,
) -> Result<(), FileError> {
    let addressed = Path::new(path);
    // The approval and any always-allow grant bind to the addressed
    // spelling, so the bytes must land on exactly that entry: a path
    // under the workspace that traverses a symlink (leaf or
    // intermediate) is refused rather than followed to a file the gate
    // never named — the repo-shipped-symlink case (ADR-permission-modes-gate-mutations-no-os-sandbox; audit
    // run-3 finding `write-grant-symlink-landing`). The error names the
    // resolved target — the model may address it directly, and the user
    // then approves the real path. Paths outside the workspace are
    // exempt: they arrive already absolute (engine temp files under
    // macOS's symlinked /var, dotfile setups that symlink ~/.zshrc), so
    // their spelling carries no workspace entry to impersonate.
    let confined = addressed.starts_with(root);
    if confined {
        // The landing canonicalizes: on Windows that spells verbatim
        // (`\\?\C:\…`), so compare against the unwrapped form — an
        // unresolved case difference still refuses (fail-safe), and the
        // error names the resolved spelling for the retry.
        let landing = strip_verbatim(
            resolve_landing(addressed).map_err(|error| io_file_error(&error, path))?,
        );
        if landing != addressed {
            return Err(FileError::with_path(
                FileErrorCode::PermissionDenied,
                format!(
                    "{path} traverses a symlink; refusing to write through it. \
                     Address the resolved path {} directly if that target is intended.",
                    landing.display()
                ),
                path,
            ));
        }
    }
    if let Some(parent) = addressed.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| io_file_error(&error, &format!("{}/", parent.display())))?;
    }
    let bytes = match content {
        WriteContent::Text(text) => text.as_bytes(),
        WriteContent::Bytes(bytes) => bytes.as_slice(),
    };
    if !append {
        // A whole-file write replaces atomically: a crash mid-write must
        // not leave a half-written file for a resumed Turn to build on
        // (ADR-turns-resume-from-an-intent-journal). A confined path was
        // proven symlink-free above, and the rename replaces the entry
        // itself; an outside path keeps writing through its symlink, as
        // the open did.
        let target = if confined {
            addressed.to_path_buf()
        } else {
            std::fs::canonicalize(addressed).unwrap_or_else(|_| addressed.to_path_buf())
        };
        return replace_atomically(&target, bytes).map_err(|error| io_file_error(&error, path));
    }
    let mut options = std::fs::OpenOptions::new();
    options
        .write(true)
        .create(true)
        .append(append)
        .truncate(!append);
    // TOCTOU backstop for a confined leaf: never open through a symlink
    // swapped in after the landing check above.
    #[cfg(unix)]
    if confined {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options.open(path).map_err(|error| {
        #[cfg(unix)]
        if error.raw_os_error() == Some(libc::ELOOP) {
            return FileError::with_path(
                FileErrorCode::PermissionDenied,
                format!("{path} is a symlink; refusing to write through it"),
                path,
            );
        }
        io_file_error(&error, path)
    })?;
    std::io::Write::write_all(&mut file, bytes).map_err(|error| io_file_error(&error, path))
}

/// Replace `path` with `bytes` through a synced sibling temp file and a
/// rename, keeping the existing file's permissions.
fn replace_atomically(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or(Path::new("."));
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temp = parent.join(format!(".{name}.holt-write-{}", uuid::Uuid::new_v4()));
    let result = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temp)?;
        std::io::Write::write_all(&mut file, bytes)?;
        file.sync_all()?;
        if let Ok(meta) = std::fs::metadata(path) {
            std::fs::set_permissions(&temp, meta.permissions())?;
        }
        std::fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

impl FileSystem for LocalExecutionEnv {
    fn cwd(&self) -> String {
        self.cwd.clone()
    }

    fn absolute_path<'a>(
        &'a self,
        path: &'a str,
        _abort_signal: Option<CancellationToken>,
    ) -> BoxFuture<'a, Result<String, FileError>> {
        Box::pin(async move { Ok(to_absolute(&self.cwd, path)) })
    }

    fn join_path<'a>(
        &'a self,
        parts: &'a [String],
        _abort_signal: Option<CancellationToken>,
    ) -> BoxFuture<'a, Result<String, FileError>> {
        Box::pin(async move {
            let joined = parts.join("/");
            Ok(to_absolute(&self.cwd, &joined))
        })
    }

    fn read_text_file<'a>(
        &'a self,
        path: &'a str,
        _abort_signal: Option<CancellationToken>,
    ) -> BoxFuture<'a, Result<String, FileError>> {
        Box::pin(async move {
            let path = to_absolute(&self.cwd, path);
            std::fs::read_to_string(&path).map_err(|error| io_file_error(&error, &path))
        })
    }

    fn read_text_lines<'a>(
        &'a self,
        path: &'a str,
        options: ReadTextLinesOptions,
        _abort_signal: Option<CancellationToken>,
    ) -> BoxFuture<'a, Result<Vec<String>, FileError>> {
        Box::pin(async move {
            let path = to_absolute(&self.cwd, path);
            let text =
                std::fs::read_to_string(&path).map_err(|error| io_file_error(&error, &path))?;
            let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
            if let Some(max_lines) = options.max_lines {
                lines.truncate(max_lines);
            }
            Ok(lines)
        })
    }

    fn read_binary_file<'a>(
        &'a self,
        path: &'a str,
        abort_signal: Option<CancellationToken>,
    ) -> BoxFuture<'a, Result<Vec<u8>, FileError>> {
        Box::pin(async move {
            let path = to_absolute(&self.cwd, path);
            // Directories have no byte content: name the situation and point
            // at `ls` instead of leaking the image codec's not-a-file error
            // (the read tool reads everything through here).
            if std::fs::metadata(&path)
                .map(|metadata| metadata.is_dir())
                .unwrap_or(false)
            {
                return Err(FileError::with_path(
                    FileErrorCode::IsDirectory,
                    format!(
                        "Is a directory: {path}. Directories cannot be read; \
use the ls tool to list a directory's entries."
                    ),
                    &path,
                ));
            }
            let error_path = path.clone();
            let read = tokio::task::spawn_blocking(move || {
                crate::images::codec::read_for_tool(Path::new(&path))
            });
            tokio::select! {
                result = read => result.map_err(|e| FileError::with_path(FileErrorCode::Unknown, e.to_string(), &error_path))?
                    .map_err(|e| FileError::with_path(FileErrorCode::Unknown, e, &error_path)),
                _ = async { match abort_signal { Some(signal) => signal.cancelled().await, None => pending().await } } =>
                    Err(FileError::with_path(FileErrorCode::Unknown, "Read interrupted", &error_path)),
            }
        })
    }

    fn write_file<'a>(
        &'a self,
        path: &'a str,
        content: &'a WriteContent,
        _abort_signal: Option<CancellationToken>,
    ) -> BoxFuture<'a, Result<(), FileError>> {
        Box::pin(async move {
            let path = to_absolute(&self.cwd, path);
            write_to_file(Path::new(&self.cwd), &path, content, false)
        })
    }

    fn append_file<'a>(
        &'a self,
        path: &'a str,
        content: &'a WriteContent,
        _abort_signal: Option<CancellationToken>,
    ) -> BoxFuture<'a, Result<(), FileError>> {
        Box::pin(async move {
            let path = to_absolute(&self.cwd, path);
            write_to_file(Path::new(&self.cwd), &path, content, true)
        })
    }

    fn rename_file<'a>(
        &'a self,
        source_path: &'a str,
        destination_path: &'a str,
        _abort_signal: Option<CancellationToken>,
    ) -> BoxFuture<'a, Result<(), FileError>> {
        Box::pin(async move {
            let source_path = to_absolute(&self.cwd, source_path);
            let destination_path = to_absolute(&self.cwd, destination_path);
            if let Some(parent) = Path::new(destination_path.as_str()).parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| io_file_error(&error, &format!("{}/", parent.display())))?;
            }
            std::fs::rename(&source_path, &destination_path)
                .map_err(|error| io_file_error(&error, &source_path))
        })
    }

    fn file_info<'a>(
        &'a self,
        path: &'a str,
        _abort_signal: Option<CancellationToken>,
    ) -> BoxFuture<'a, Result<FileInfo, FileError>> {
        Box::pin(async move {
            let path = to_absolute(&self.cwd, path);
            std::fs::symlink_metadata(&path)
                .map(|metadata| entry_info(Path::new(&path), metadata))
                .map_err(|error| io_file_error(&error, &path))
        })
    }

    fn list_dir<'a>(
        &'a self,
        path: &'a str,
        _abort_signal: Option<CancellationToken>,
    ) -> BoxFuture<'a, Result<Vec<FileInfo>, FileError>> {
        Box::pin(async move {
            let path = to_absolute(&self.cwd, path);
            let mut entries = Vec::new();
            let reader = std::fs::read_dir(&path).map_err(|error| io_file_error(&error, &path))?;
            for entry in reader {
                let entry = entry.map_err(|error| io_file_error(&error, &path))?;
                // Broken symlinks list as entries with no metadata; skip them
                // rather than failing the whole listing.
                if let Ok(metadata) = entry.metadata() {
                    entries.push(entry_info(&entry.path(), metadata));
                }
            }
            entries.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(entries)
        })
    }

    fn canonical_path<'a>(
        &'a self,
        path: &'a str,
        _abort_signal: Option<CancellationToken>,
    ) -> BoxFuture<'a, Result<String, FileError>> {
        Box::pin(async move {
            let path = to_absolute(&self.cwd, path);
            std::fs::canonicalize(&path)
                .map(|path| addressed_canonical(&path))
                .map_err(|error| io_file_error(&error, &path))
        })
    }

    fn exists<'a>(
        &'a self,
        path: &'a str,
        _abort_signal: Option<CancellationToken>,
    ) -> BoxFuture<'a, Result<bool, FileError>> {
        Box::pin(async move {
            Ok(Path::new(&to_absolute(&self.cwd, path))
                .symlink_metadata()
                .is_ok())
        })
    }

    fn create_dir<'a>(
        &'a self,
        path: &'a str,
        options: CreateDirOptions,
        _abort_signal: Option<CancellationToken>,
    ) -> BoxFuture<'a, Result<(), FileError>> {
        Box::pin(async move {
            let result = if options.recursive.unwrap_or(true) {
                std::fs::create_dir_all(path)
            } else {
                std::fs::create_dir(path)
            };
            result.map_err(|error| io_file_error(&error, path))
        })
    }

    fn remove<'a>(
        &'a self,
        path: &'a str,
        options: RemoveOptions,
        _abort_signal: Option<CancellationToken>,
    ) -> BoxFuture<'a, Result<(), FileError>> {
        Box::pin(async move {
            let metadata = match Path::new(path).symlink_metadata() {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    if options.force.unwrap_or(false) {
                        return Ok(());
                    }
                    return Err(io_file_error(&error, path));
                }
                Err(error) => return Err(io_file_error(&error, path)),
            };
            let result = if metadata.is_dir() && !metadata.file_type().is_symlink() {
                if options.recursive.unwrap_or(false) {
                    std::fs::remove_dir_all(path)
                } else {
                    std::fs::remove_dir(path)
                }
            } else {
                std::fs::remove_file(path)
            };
            result.map_err(|error| io_file_error(&error, path))
        })
    }

    fn create_temp_dir<'a>(
        &'a self,
        prefix: &'a str,
        _abort_signal: Option<CancellationToken>,
    ) -> BoxFuture<'a, Result<String, FileError>> {
        Box::pin(async move {
            let dir = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir)
                .map(|_| dir.to_string_lossy().into_owned())
                .map_err(|error| io_file_error(&error, &dir.to_string_lossy()))
        })
    }

    fn create_temp_file<'a>(
        &'a self,
        options: &'a CreateTempFileOptions,
        _abort_signal: Option<CancellationToken>,
    ) -> BoxFuture<'a, Result<String, FileError>> {
        Box::pin(async move {
            let name = format!(
                "{}tmp-{}{}",
                options.prefix.as_deref().unwrap_or(""),
                uuid::Uuid::new_v4(),
                options.suffix.as_deref().unwrap_or("")
            );
            let path = std::env::temp_dir().join(name);
            std::fs::File::create(&path)
                .map(|_| path.to_string_lossy().into_owned())
                .map_err(|error| io_file_error(&error, &path.to_string_lossy()))
        })
    }

    fn cleanup(&self) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }
}

fn io_execution_error(error: &std::io::Error) -> ExecutionError {
    ExecutionError::new(ExecutionErrorCode::SpawnError, error.to_string())
}

#[cfg(unix)]
pub(crate) struct ShellProcessGroup {
    id: Option<u32>,
    record: Option<std::path::PathBuf>,
}

#[cfg(unix)]
impl ShellProcessGroup {
    pub(crate) fn untracked(child: &tokio::process::Child) -> Self {
        Self {
            id: child.id(),
            record: None,
        }
    }

    fn signal(&self, signal: libc::c_int) -> bool {
        let Some(id) = self.id else { return false };
        // SAFETY: the child was spawned with process_group(0), so its PID
        // identifies only this execution's process group.
        if unsafe { libc::kill(-(id as libc::pid_t), signal) } == 0 {
            return true;
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            tracing::warn!(pid = id, %error, "could not signal shell process group");
        }
        false
    }
}

#[cfg(unix)]
impl Drop for ShellProcessGroup {
    fn drop(&mut self) {
        // Also covers the execution future being dropped during cleanup.
        self.signal(libc::SIGKILL);
        if let Some(record) = &self.record {
            crate::shell_groups::forget(record);
        }
    }
}

/// A Windows Job Object around one shell execution. `kill_on_drop` reaches
/// only the direct child; the job's KILL_ON_JOB_CLOSE limit extends that to
/// the descendants *spawned after the assignment* — closing the last handle
/// (this guard's drop: abort, timeout, or Holt's exit) kills whatever
/// survives, the moral equivalent of the unix process group's signals.
///
/// The assignment happens on the spawned child, so anything it forks in the
/// instant before `AssignProcessToJobObject` returns is outside the job.
/// Closing that window would take CREATE_SUSPENDED + resume, which tokio's
/// `Command` does not expose; the binding is best-effort by construction.
#[cfg(windows)]
pub(crate) struct ShellJob(Option<windows_sys::Win32::Foundation::HANDLE>);

#[cfg(windows)]
impl ShellJob {
    pub(crate) fn assign(child: &tokio::process::Child) -> Self {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };
        // SAFETY: the job handle is ours to close on every path; the child's
        // process handle is borrowed for the assignment call only.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job == 0 {
                return Self(None);
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let configured = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const std::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            let assigned = child.raw_handle().is_some_and(|process| {
                AssignProcessToJobObject(job, process as windows_sys::Win32::Foundation::HANDLE)
                    != 0
            });
            if configured != 0 && assigned {
                Self(Some(job))
            } else {
                CloseHandle(job);
                Self(None)
            }
        }
    }

    /// Processes still alive in the job. Called after the direct child was
    /// reaped, so any count is descendants the command left behind.
    pub(crate) fn active_processes(&self) -> u32 {
        use windows_sys::Win32::System::JobObjects::{
            JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JobObjectBasicAccountingInformation,
            QueryInformationJobObject,
        };
        let Some(job) = self.0 else {
            return 0;
        };
        let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION;
        // SAFETY: the handle is owned and outlives the call; `zeroed` is the
        // documented initialization for this POD struct, which is then
        // written by value into caller-owned memory.
        let queried = unsafe {
            info = std::mem::zeroed();
            QueryInformationJobObject(
                job,
                JobObjectBasicAccountingInformation,
                &mut info as *mut _ as *mut std::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                std::ptr::null_mut(),
            )
        };
        if queried == 0 {
            0
        } else {
            info.ActiveProcesses
        }
    }

    /// Terminate every process in the job so descendants release handles
    /// (such as temporary working directories) before cleanup.
    pub(crate) fn terminate(&self) {
        if let Some(job) = self.0 {
            // SAFETY: `self.0` holds a valid job object handle until `Drop`.
            unsafe { windows_sys::Win32::System::JobObjects::TerminateJobObject(job, 1) };
        }
    }
}

#[cfg(windows)]
impl Drop for ShellJob {
    fn drop(&mut self) {
        if let Some(job) = self.0.take() {
            unsafe { windows_sys::Win32::Foundation::CloseHandle(job) };
        }
    }
}

impl Shell for LocalExecutionEnv {
    fn exec<'a>(
        &'a self,
        command: &'a str,
        options: Option<&'a ShellExecOptions>,
    ) -> BoxFuture<'a, Result<ShellExecResult, ExecutionError>> {
        Box::pin(async move {
            let cwd = options
                .and_then(|options| options.cwd.clone())
                .unwrap_or_else(|| self.cwd.clone());
            // `-l` sources the user's login profiles — the shell owns PATH and
            // the rest of its environment, so no probe or override here (see
            // `shell_env`). `-c` keeps the session non-interactive: no prompt,
            // no stdin reads, exit code straight from the command. On Windows
            // `command_args` swaps `-lc` for cmd's `/d /s /c` unless the
            // resolved shell is a real sh.
            let mut cmd = Command::new(&self.shell);
            cmd.args(crate::shell_env::command_args(&self.shell))
                .arg(command)
                .current_dir(&cwd)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            #[cfg(unix)]
            cmd.process_group(0);
            // A console child of a GUI-subsystem parent would flash its own
            // window per command; stdio here is fully piped.
            #[cfg(windows)]
            cmd.creation_flags(crate::shell_env::CREATE_NO_WINDOW);
            match options.and_then(|options| options.inherit_env) {
                Some(false) => {
                    cmd.env_clear();
                    cmd.env(
                        "PATH",
                        if cfg!(windows) {
                            r"C:\Windows\System32"
                        } else {
                            "/usr/bin:/bin:/usr/sbin:/sbin"
                        },
                    );
                    if let Some(env) = options.and_then(|options| options.env.as_ref()) {
                        cmd.envs(env);
                    }
                }
                _ => {
                    if let Some(env) = options.and_then(|options| options.env.as_ref()) {
                        cmd.envs(env);
                    }
                }
            }
            let mut child = cmd.spawn().map_err(|error| io_execution_error(&error))?;
            #[cfg(unix)]
            let mut group = ShellProcessGroup {
                id: child.id(),
                record: self
                    .shell_groups
                    .as_deref()
                    .zip(child.id())
                    .and_then(|(dir, id)| crate::shell_groups::record(dir, id)),
            };
            // The job extends kill_on_drop's reach to the whole descendant
            // tree; its handle closes at abort/timeout, killing survivors.
            #[cfg(windows)]
            let job = ShellJob::assign(&child);
            // Readers own their pipes; capped so `cat huge.log` cannot balloon
            // memory ahead of the bash tool's own truncation.
            async fn read_capped<R: tokio::io::AsyncRead + Unpin>(mut pipe: Option<R>) -> String {
                let mut buffer = Vec::new();
                if let Some(pipe) = pipe.as_mut() {
                    let _ = pipe.take(EXEC_OUTPUT_CAP).read_to_end(&mut buffer).await;
                }
                String::from_utf8_lossy(&buffer).into_owned()
            }
            let stdout = child.stdout.take();
            let stderr = child.stderr.take();

            let aborted = options.and_then(|options| options.abort_signal.clone());
            let timeout = options
                .and_then(|options| options.timeout)
                .map(Duration::from_secs_f64);
            let result = {
                // Output pipes can outlive the shell when descendants inherit
                // them. Keep the entire wait cancellable, with no detached readers.
                let execution = async {
                    let (status, stdout, stderr) =
                        tokio::join!(child.wait(), read_capped(stdout), read_capped(stderr),);
                    status
                        .map(|status| (status, stdout, stderr))
                        .map_err(|error| io_execution_error(&error))
                };
                tokio::select! {
                    biased;
                    _ = async {
                        match aborted.as_ref() {
                            Some(signal) => signal.cancelled().await,
                            None => pending::<()>().await,
                        }
                    } => Err(ExecutionError::new(
                        ExecutionErrorCode::Aborted,
                        "command aborted",
                    )),
                    _ = async {
                        match timeout {
                            Some(budget) => sleep(budget).await,
                            None => pending::<()>().await,
                        }
                    } => Err(ExecutionError::new(
                        ExecutionErrorCode::Timeout,
                        format!("command exceeded its timeout: {command}"),
                    )),
                    result = execution => result,
                }
            };
            let (status, stdout, stderr) = match result {
                Ok(result) => {
                    #[cfg(unix)]
                    {
                        group.id = None;
                    }
                    // A completed command's survivors are not ours to kill
                    // (the unix group is disarmed above). With nobody left,
                    // the job handle closes here; with survivors, detach it —
                    // they die, with the job, when Holt exits. The forgotten
                    // handle is the cost: one per command that leaves a
                    // process behind, held for the life of the app.
                    #[cfg(windows)]
                    if job.active_processes() > 0 {
                        std::mem::forget(job);
                    }
                    result
                }
                Err(error) => {
                    #[cfg(unix)]
                    {
                        if group.signal(libc::SIGTERM) {
                            sleep(Duration::from_millis(250)).await;
                        }
                        group.signal(libc::SIGKILL);
                        group.id = None;
                    }
                    // Closing the job's last handle kills the surviving
                    // descendants before the direct child is reaped.
                    #[cfg(windows)]
                    drop(job);
                    // Reap the direct child even if the shell already exited
                    // and it was only a descendant's output pipe holding us up.
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                    return Err(error);
                }
            };
            if let Some(options) = options {
                if let Some(listener) = options.on_stdout.as_ref()
                    && let Err(_error) = listener(&stdout)
                {
                    return Err(ExecutionError::new(
                        ExecutionErrorCode::CallbackError,
                        "stdout listener failed",
                    ));
                }
                if let Some(listener) = options.on_stderr.as_ref()
                    && listener(&stderr).is_err()
                {
                    return Err(ExecutionError::new(
                        ExecutionErrorCode::CallbackError,
                        "stderr listener failed",
                    ));
                }
            }
            Ok(ShellExecResult {
                stdout,
                stderr,
                exit_code: status.code().unwrap_or(-1),
            })
        })
    }

    fn cleanup(&self) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }
}

/// Rebuild a harness tool as a plain [`AgentTool`] whose `execute` injects
/// the shared [`ExecutionToolContext`] — what
/// `AgentHarnessTool::to_agent_tool` does, but with a working context
/// instead of an empty one (the built-ins reject calls without it).
fn with_execution_context(tool: AgentHarnessTool, context: &AgentToolContext) -> AgentTool {
    let execute = Arc::clone(&tool.execute);
    let context = Arc::clone(context);
    AgentTool {
        name: tool.name,
        label: tool.label,
        description: tool.description,
        parameters: tool.parameters,
        constrained_sampling: tool.constrained_sampling,
        prepare_arguments: tool.prepare_arguments,
        execution_mode: tool.execution_mode,
        execute: Arc::new(move |tool_call_id, params, signal, on_update| {
            (execute)(tool_call_id, params, signal, on_update, &context)
        }),
    }
}

/// The toolset handed to the agent loop: holt-core's built-in read/write/
/// edit/bash, all running against one environment rooted at `cwd`, plus
/// holt's own content-search and web-fetch tools, exposed to the agent as
/// `grep` and `web_fetch` — and `web_search` when a backend is configured
/// (no backend means the tool is absent, never registered-and-erroring).
#[cfg(test)]
pub(crate) fn execution_tools(cwd: &str) -> Vec<AgentTool> {
    execution_tools_for_model(cwd, true, None, None, None, None, None)
}

/// The per-Turn write-attribution handle (ADR-turn-change-sets-and-review): the tools record the
/// paths they mutate; the Turn change set keeps only attributed files, so
/// another chat's concurrent work in the same working tree never lands in
/// this Turn's card. Cloned per tool; the set is shared. `None` on runs
/// without a Turn (compaction) — nothing records, nothing filters.
///
/// With a step log, each call that changed files also records a step
/// checkpoint (ADR-step-checkpoints-in-a-chat-owned-object-store).
#[derive(Clone)]
pub(crate) struct ChangeAttribution {
    set: Arc<Attribution>,
    git: Git,
    steps: Option<crate::checkpoints::StepLog>,
}

impl ChangeAttribution {
    pub(crate) fn new(
        set: Arc<Attribution>,
        git: Git,
        steps: Option<crate::checkpoints::StepLog>,
    ) -> Self {
        Self { set, git, steps }
    }

    /// A write/edit target's side before the call, when the Turn
    /// checkpoints, kept on disk while the call runs. Best-effort: a failed
    /// read records no step.
    async fn before_write(
        &self,
        cwd: &str,
        path: &str,
        call: (&str, &str),
    ) -> Option<(String, CheckpointSide, Option<RunningCall>)> {
        let steps = self.steps.as_ref()?;
        let (relative, before) = self
            .git
            .path_checkpoint(cwd, steps.store(), path)
            .await
            .ok()
            .flatten()?;
        let running = steps.begin(
            call.0,
            call.1,
            cwd,
            CallStart::Path {
                path: relative.clone(),
                before: before.clone(),
            },
        );
        Some((relative, before, running))
    }

    /// Keep a bash window's start on disk while the command runs.
    fn begin_window(
        &self,
        cwd: &str,
        call: (&str, &str),
        window: &WindowStart,
    ) -> Option<RunningCall> {
        let start = window.start.clone()?;
        self.steps.as_ref()?.begin(call.0, call.1, cwd, start)
    }

    /// A write/edit target's path, resolved to the repo-root-relative
    /// form the capture vocabulary uses, and — with its before side — its
    /// step. Recording is best-effort: an unresolved path attributes
    /// nothing, never fails the tool.
    async fn record_tool_path(
        &self,
        cwd: &str,
        path: &str,
        call: (&str, &str),
        before: Option<(String, CheckpointSide, Option<RunningCall>)>,
    ) {
        if let Some(relative) = self.git.repo_relative(cwd, path).await {
            self.set.record([relative]);
        }
        let (Some(steps), Some((relative, before, _running))) = (&self.steps, before) else {
            return;
        };
        if let Ok(Some((_, after))) = self.git.path_checkpoint(cwd, steps.store(), path).await
            && after != before
        {
            steps.append(
                call.0,
                call.1,
                vec![CheckpointFile {
                    path: relative,
                    before,
                    after,
                }],
            );
        }
    }

    /// A bash command's window start: the current uncommitted section map,
    /// plus the before sides a step checkpoint needs.
    async fn window_start(&self, cwd: &str) -> WindowStart {
        self.git
            .window_start(cwd, self.steps.as_ref().map(|steps| steps.store()))
            .await
    }

    /// Attribute a bash command's writes: every path whose section changed
    /// across the command's window (creations, modifications, deletions).
    /// Runs after the command whatever its exit code — a failed command's
    /// partial writes still happened.
    async fn record_bash_delta(&self, cwd: &str, call: (&str, &str), before: WindowStart) {
        let after = self.git.changed_sections(cwd).await;
        let touched = after
            .iter()
            .filter(|(path, text)| before.sections.get(*path) != Some(*text))
            .map(|(path, _)| path.clone())
            .chain(
                before
                    .sections
                    .keys()
                    .filter(|path| !after.contains_key(*path))
                    .cloned(),
            )
            .collect::<Vec<_>>();
        self.set.record(touched.iter().cloned());
        let Some(steps) = &self.steps else {
            return;
        };
        if touched.is_empty() {
            return;
        }
        match self
            .git
            .window_checkpoint(cwd, steps.store(), before, touched)
            .await
        {
            Ok(Some(files)) => steps.append(call.0, call.1, files),
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(target: "holt::checkpoints", %error, "could not store a step checkpoint");
            }
        }
    }
}

/// Wrap a write/edit tool so a successful call records its target path.
fn attribute_tool(
    mut tool: AgentTool,
    attribution: Option<&ChangeAttribution>,
    cwd: &str,
) -> AgentTool {
    let Some(attribution) = attribution else {
        return tool;
    };
    let attribution = attribution.clone();
    let cwd = cwd.to_string();
    let name = tool.name.clone();
    let execute = Arc::clone(&tool.execute);
    tool.execute = Arc::new(move |id, params, signal, update| {
        let attribution = attribution.clone();
        let cwd = cwd.clone();
        let name = name.clone();
        let call = id.to_string();
        let path = params
            .get("path")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let future = execute(id, params, signal, update);
        Box::pin(async move {
            let before = match path.as_deref() {
                Some(path) => attribution.before_write(&cwd, path, (&call, &name)).await,
                None => None,
            };
            let result = future.await;
            if result.is_ok()
                && let Some(path) = path.as_deref()
            {
                attribution
                    .record_tool_path(&cwd, path, (&call, &name), before)
                    .await;
            }
            result
        })
    });
    tool
}

/// Wrap the read tool so a successful read registers the content version
/// the conversation saw — what a later write on the same file is checked
/// against (dynamic-orchestration task 17; [`crate::orchestration::writes`]).
fn guard_read(mut tool: AgentTool, guard: Option<&Arc<WriteGuard>>, cwd: &str) -> AgentTool {
    let Some(guard) = guard else {
        return tool;
    };
    let guard = Arc::clone(guard);
    let cwd = cwd.to_string();
    let execute = Arc::clone(&tool.execute);
    tool.execute = Arc::new(move |id, params, signal, update| {
        let path = params
            .get("path")
            .and_then(serde_json::Value::as_str)
            .map(|path| PathBuf::from(to_absolute(&cwd, path)));
        let future = execute(id, params, signal, update);
        let guard = Arc::clone(&guard);
        Box::pin(async move {
            match path {
                Some(path) => guard.read(&path, future).await,
                None => future.await,
            }
        })
    });
    tool
}

/// Wrap a known-path write (`write`, `edit`) in the shared-write guard:
/// the workspace's shared permit, the path lock, the version check, then
/// the call, then its record. A refusal is the tool's error — worded for
/// the executor that must re-read — and nothing moves. The call's
/// arguments say what it means to change (dynamic-orchestration task 22):
/// a change that overlaps another side's is recorded as a conflict, and
/// one that walks into an undecided conflict parks for the user's ruling
/// — the call's own abort signal ends the park.
fn guard_write(
    mut tool: AgentTool,
    guard: Option<&Arc<WriteGuard>>,
    cwd: &str,
    kind: &'static str,
) -> AgentTool {
    let Some(guard) = guard else {
        return tool;
    };
    let guard = Arc::clone(guard);
    let cwd = cwd.to_string();
    let execute = Arc::clone(&tool.execute);
    tool.execute = Arc::new(move |id, params, signal, update| {
        let path = params
            .get("path")
            .and_then(serde_json::Value::as_str)
            .map(|path| PathBuf::from(to_absolute(&cwd, path)));
        let intent = crate::orchestration::conflicts::Intent::of_call(kind, params);
        let cancel = signal.cloned();
        let call = id.to_string();
        let future = execute(id, params, signal, update);
        let guard = Arc::clone(&guard);
        Box::pin(async move {
            match path {
                Some(path) => {
                    guard
                        .write_intent(&path, kind, &call, intent.as_ref(), cancel.as_ref(), future)
                        .await
                }
                None => future.await,
            }
        })
    });
    tool
}

/// Wrap a tool whose write set cannot be known ahead — bash, an MCP tool
/// — so the call runs inside the workspace's EXCLUSIVE command window
/// (dynamic-orchestration task 18; [`crate::orchestration::writes`]): no
/// known-path write and no second window lands while it runs, reads stay
/// open, and dropping the call — a cancel, a timeout the caller enforces —
/// releases the window. Both Git snapshots and the checkpoint belong
/// inside the window, including when the command fails.
fn guard_command(
    mut tool: AgentTool,
    guard: Option<&Arc<WriteGuard>>,
    attribution: Option<&ChangeAttribution>,
    cwd: &str,
) -> AgentTool {
    let attribution = attribution.cloned();
    let guard = guard.cloned();
    let cwd = cwd.to_string();
    let name = tool.name.clone();
    let execute = Arc::clone(&tool.execute);
    tool.execute = Arc::new(move |id, params, signal, update| {
        let call = id.to_string();
        // What the call ran, kept for its evidence before `params` goes.
        let command = match params.get("command").and_then(serde_json::Value::as_str) {
            Some(command) => command.to_owned(),
            None => serde_json::to_string(params).unwrap_or_default(),
        };
        let future = execute(id, params, signal, update);
        let attribution = attribution.clone();
        let guard = guard.clone();
        let cwd = cwd.clone();
        let name = name.clone();
        Box::pin(async move {
            // Waiting for another writer must not count its changes as ours.
            let window = match &guard {
                Some(guard) => Some(guard.open_command_window(Path::new(&cwd)).await),
                None => None,
            };
            let before = match &attribution {
                Some(attribution) => Some(attribution.window_start(&cwd).await),
                None => None,
            };
            let running = match (&attribution, &before) {
                (Some(attribution), Some(before)) => {
                    attribution.begin_window(&cwd, (&call, &name), before)
                }
                _ => None,
            };
            let result = future.await;
            if let (Some(attribution), Some(before)) = (&attribution, before) {
                attribution
                    .record_bash_delta(&cwd, (&call, &name), before)
                    .await;
            }
            drop(running);
            if let Some(window) = window {
                window.record(&call, &command_outcome(&name, &command, &result));
            }
            result
        })
    });
    tool
}

/// The largest command output an evidence record keeps (it mirrors the
/// evidence slice's own cap).
const EVIDENCE_OUTPUT_LIMIT: usize = 64 * 1024;

/// What a command call returned, as its evidence keeps it (task 19): the
/// command, its exit status, and its output. A clean call exited 0; a
/// failure names the shell's exit code when it carries one — a timeout or
/// a spawn failure has none, and so does a tool that is not a shell
/// command.
fn command_outcome(
    tool: &str,
    command: &str,
    result: &Result<holt_core::agent::types::AgentToolResult, String>,
) -> crate::orchestration::evidence::CommandOutcome {
    let (exit_code, output, tool_truncated) = match result {
        Ok(result) => (
            Some(0),
            result
                .content
                .iter()
                .filter_map(|block| match block {
                    holt_core::ai::types::BlockContent::Text(text) => Some(text.text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
            result
                .details
                .pointer("/truncation/truncated")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
        ),
        Err(message) => (exit_code_of(message), message.clone(), false),
    };
    let truncated = tool_truncated || output.len() > EVIDENCE_OUTPUT_LIMIT;
    crate::orchestration::evidence::CommandOutcome {
        command: format!("{tool} {command}"),
        exit_code,
        output,
        truncated,
    }
}

/// The exit code in a shell failure's message ("Command exited with code
/// N"), when it carries one.
fn exit_code_of(message: &str) -> Option<i64> {
    // Bash appends the actual status after stdout. Never accept success
    // from the output of a failed, timed out or aborted call.
    message
        .lines()
        .last()?
        .strip_prefix("Command exited with code ")?
        .parse()
        .ok()
        .filter(|code| *code != 0)
}

/// The command window for a tool mounted outside this module (an MCP
/// tool — it may write files the engine never sees named): the same
/// exclusive window bash runs in, with no Turn attribution of its own.
pub(crate) fn guard_external_command(
    tool: AgentTool,
    guard: Option<&Arc<WriteGuard>>,
    cwd: &str,
) -> AgentTool {
    guard_command(tool, guard, None, cwd)
}

/// The Turn's toolset. With `shell_groups`, the shell records each
/// command's process group there while it runs (see [`crate::shell_groups`]).
/// With `guard`, reads register their version, writes and commands pass the
/// cross-environment write coordination (dynamic-orchestration task 17) —
/// `None` on the preview pass, whose tools never execute.
pub(crate) fn execution_tools_for_model(
    cwd: &str,
    allow_images: bool,
    search_backend: Option<Arc<dyn web_search::SearchBackend>>,
    attribution: Option<ChangeAttribution>,
    guard: Option<Arc<WriteGuard>>,
    shell_groups: Option<std::path::PathBuf>,
    exec_shell: Option<String>,
) -> Vec<AgentTool> {
    let mut env = LocalExecutionEnv::new(cwd).with_exec_shell(exec_shell);
    env.shell_groups = shell_groups;
    let env: Arc<dyn ExecutionEnv> = Arc::new(env);
    let context = ExecutionToolContext { env }.into_tool_context();
    let mut tools = vec![
        guard_read(image_read_tool(&context, allow_images), guard.as_ref(), cwd),
        guard_write(
            attribute_tool(
                with_execution_context(create_write_tool(), &context),
                attribution.as_ref(),
                cwd,
            ),
            guard.as_ref(),
            cwd,
            "write",
        ),
        guard_write(
            attribute_tool(
                with_execution_context(create_edit_tool(), &context),
                attribution.as_ref(),
                cwd,
            ),
            guard.as_ref(),
            cwd,
            "edit",
        ),
        guard_command(
            bash_tool(&context),
            guard.as_ref(),
            attribution.as_ref(),
            cwd,
        ),
        grep::create_grep_tool(cwd),
        ls::create_ls_tool(cwd),
        web_fetch::create_web_fetch_tool(),
        ask_user::create_ask_user_tool(),
    ];
    if let Some(backend) = search_backend {
        tools.push(web_search::create_web_search_tool(backend));
    }
    tools
}

pub(crate) use current_time::create_current_time_tool;
pub(crate) use model_setup::create_choose_provider_tool;
pub(crate) use model_setup::create_model_proposal_tool;
pub(crate) use model_setup::create_request_provider_key_tool;
pub(crate) use read_chat::create_read_chat_tool;
pub(crate) use schedule_routine::create_schedule_routine_tool;
pub(crate) use todo::create_todo_tool;
pub use web_search::{SearchBackend, SearchHit, SearchResults};

/// Foreground commands get a bounded wait. The engine applies no timeout of
/// its own (holt-core leaves it optional by design), so a runaway command — a
/// recursive scan over `target/`, a server process inheriting the output
/// pipe — would otherwise hang the tool until the user aborts.
const DEFAULT_BASH_TIMEOUT_SECONDS: f64 = 300.0;

/// The shell agent commands run under: the `exec_shell` override when set
/// (the crash eval's container wrapper), else the user's agent shell. The
/// same resolution `LocalExecutionEnv::with_exec_shell` applies — kept as
/// its own helper so the background process tools spawn with byte-identical
/// shell semantics.
pub(crate) fn resolved_agent_shell(exec_shell: Option<&str>) -> String {
    exec_shell
        .filter(|shell| !shell.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(agent_shell)
}

/// Injected at the params level, not the exec layer, so holt-core's timeout
/// validation and its "timed out after N seconds" message report the
/// effective value.
fn apply_default_bash_timeout(params: &mut serde_json::Value) {
    if let Some(object) = params.as_object_mut()
        && !object.contains_key("timeout")
    {
        object.insert("timeout".into(), DEFAULT_BASH_TIMEOUT_SECONDS.into());
    }
}

/// The holt-core bash tool, retargeted to the agent shell — Git Bash when
/// installed on Windows, the user's login shell elsewhere. The harness
/// fixes the tool *name* as `bash`; the executable choice is holt's (see
/// [`LocalExecutionEnv::exec`]) and so is the description — the shell may
/// be zsh or anything else, so the model must not assume bash syntax.
fn bash_tool(context: &AgentToolContext) -> AgentTool {
    let mut tool = with_execution_context(create_bash_tool(BashToolOptions::default()), context);
    let shell = agent_shell();
    tool.description = format!(
        "Execute a command in the user's login shell ({shell}). It runs as a non-interactive login shell in the current working directory, so the user's profile environment (PATH, toolchains) is loaded. Returns stdout and stderr. A non-zero exit code is reported as a failed call, including a plain `grep` that matches nothing (exit 1) — the `grep` tool returns 'No matches found.' as an ordinary result instead. Output is truncated to last {} lines or {}KB (whichever is hit first). If truncated, full output is saved to a temp file. Optionally provide a timeout in seconds; when omitted, a {}-second default applies.",
        DEFAULT_MAX_LINES,
        DEFAULT_MAX_BYTES / 1024,
        DEFAULT_BASH_TIMEOUT_SECONDS,
    );
    if shell.ends_with("zsh") {
        tool.description.push_str(
            " This shell is zsh, not bash: quote glob patterns (`--include=\"*.rs\"`) — an unquoted pattern that matches nothing aborts the command — and never pass a bare `=word` argument, which zsh expands as a command path.",
        );
    }
    tool.parameters["properties"]["command"]["description"] =
        "Command to execute in the user's login shell".into();
    tool.parameters["properties"]["timeout"]["description"] =
        format!("Timeout in seconds (default {DEFAULT_BASH_TIMEOUT_SECONDS} when omitted)").into();
    let execute = Arc::clone(&tool.execute);
    tool.execute = Arc::new(move |id, params, signal, update| {
        let mut params = params.clone();
        apply_default_bash_timeout(&mut params);
        execute(id, &params, signal, update)
    });
    tool
}

fn image_read_tool(context: &AgentToolContext, allow_images: bool) -> AgentTool {
    use base64::Engine as _;
    let mut tool = with_execution_context(create_read_tool(ReadToolOptions::default()), context);
    tool.description = "Read text files or images at a local path. Text supports offset/limit. Images: static PNG/JPEG and first-frame GIF/WebP, up to 25 MiB and 64 megapixels. Model input is proportionally resized to at most 2048 pixels per edge and 5 MiB PNG; source files are unchanged. Image input requires a visual model. Directories cannot be read — use `ls` to list a directory's entries.".into();
    let context = context.clone();
    tool.execute = Arc::new(move |id, params, signal, update| {
        let context = context.clone();
        let id = id.to_string();
        let params = params.clone();
        let signal = signal.cloned();
        let update = update.cloned();
        Box::pin(async move {
            // The upstream hook has no error flag; retain its failure separately
            // for this invocation, including concurrent read calls.
            let failure = Arc::new(std::sync::Mutex::new(None));
            let hook_failure = failure.clone();
            let processor = Arc::new(move |bytes: &[u8], _: &str, _: bool| {
                let bytes = bytes.to_vec();
                let failure = hook_failure.clone();
                Box::pin(async move {
                    let processed = if allow_images {
                        let permit = crate::images::PROCESSING
                            .clone()
                            .acquire_owned()
                            .await
                            .unwrap();
                        tokio::task::spawn_blocking(move || {
                            let _permit = permit;
                            crate::images::codec::model_image(&bytes)
                        })
                        .await
                        .unwrap_or_else(|error| Err(format!("Image processing failed: {error}")))
                    } else {
                        Err("The selected model does not support image input. No pixels were supplied. Text files can still be read.".into())
                    };
                    match processed {
                        Ok((bytes, hints)) => ReadImageProcessorResult::Ok {
                            data: base64::engine::general_purpose::STANDARD.encode(bytes),
                            mime_type: "image/png".into(),
                            hints,
                        },
                        Err(error) => {
                            *failure.lock().unwrap() = Some(error.clone());
                            ReadImageProcessorResult::Err(error)
                        }
                    }
                }) as BoxFuture<'static, ReadImageProcessorResult>
            });
            let read = with_execution_context(
                create_read_tool(ReadToolOptions {
                    auto_resize_images: Some(true),
                    image_processor: Some(processor),
                    max_lines: None,
                    max_bytes: None,
                }),
                &context,
            );
            let result = tokio::select! {
                result = (read.execute)(&id, &params, signal.as_ref(), update.as_ref()) => result?,
                _ = async { match signal.as_ref() { Some(signal) => signal.cancelled().await, None => pending().await } } => return Err("Image read interrupted".into()),
            };
            if signal.as_ref().is_some_and(CancellationToken::is_cancelled) {
                return Err("Image read interrupted".into());
            }
            if let Some(error) = failure.lock().unwrap().take() {
                return Err(error);
            }
            Ok(result)
        })
    });
    tool
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root() -> (String, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_string_lossy().into_owned();
        (path, dir)
    }

    #[test]
    fn normalize_absolute_keeps_unix_shapes() {
        assert_eq!(normalize_absolute("/"), "/");
        assert_eq!(normalize_absolute("/foo/bar/"), "/foo/bar");
        assert_eq!(normalize_absolute("/a/./b/../c"), "/a/c");
        assert_eq!(normalize_absolute("//foo"), "/foo");
        assert_eq!(normalize_absolute("/../../.."), "/");
        // A backslash is a legal filename character on unix, never a
        // separator — the name keeps its spelling (a Windows-rooted one
        // still converts, per the windows-shapes test below).
        assert_eq!(
            normalize_absolute("/tmp/back\\slash.txt"),
            "/tmp/back\\slash.txt"
        );
    }

    #[test]
    fn normalize_absolute_normalizes_windows_shapes() {
        assert_eq!(normalize_absolute(r"C:\foo\bar"), "C:/foo/bar");
        assert_eq!(normalize_absolute("c:/foo"), "C:/foo");
        assert_eq!(normalize_absolute(r"\\?\C:\foo"), "C:/foo");
        assert_eq!(
            normalize_absolute(r"\\?\UNC\server\share\foo\bar"),
            "//server/share/foo/bar"
        );
        assert_eq!(
            normalize_absolute(r"\\server\share\foo\.."),
            "//server/share"
        );
        assert_eq!(normalize_absolute("C:/.."), "C:/");
        assert_eq!(normalize_absolute("C:/"), "C:/");
        assert_eq!(normalize_absolute("C:"), "C:/");
    }

    // Unix spellings pin the unix join; Windows spellings are covered by
    // the cfg(windows) test below.
    #[cfg(unix)]
    #[test]
    fn to_absolute_resolves_against_the_cwd() {
        assert_eq!(to_absolute("/repo", "src/main.rs"), "/repo/src/main.rs");
        assert_eq!(to_absolute("/repo", "/etc/passwd"), "/etc/passwd");
        assert_eq!(to_absolute("/repo", "a/./b/../c"), "/repo/a/c");
    }

    #[cfg(windows)]
    #[test]
    fn to_absolute_treats_drive_relative_and_unix_shapes_as_relative_on_windows() {
        assert_eq!(
            to_absolute(r"C:\repo", r"src\main.rs"),
            "C:/repo/src/main.rs"
        );
        // A bare `/x` or `\x` has no root of its own on Windows; joining
        // the cwd keeps it inside the workspace fence.
        assert_eq!(to_absolute(r"C:\repo", "/etc/passwd"), "C:/repo/etc/passwd");
        assert_eq!(
            to_absolute(r"C:\repo", r"\etc\passwd"),
            "C:/repo/etc/passwd"
        );
        assert_eq!(to_absolute(r"C:\repo", r"D:\other\x"), "D:/other/x");
        assert_eq!(
            to_absolute(r"C:\repo", r"\\server\share\x"),
            "//server/share/x"
        );
    }

    #[test]
    fn the_env_anchor_takes_the_addressed_spelling() {
        let (root, _guard) = temp_root();
        let env = LocalExecutionEnv::new(&root);
        let cwd = env.cwd();
        // Canonicalized, never verbatim, and in the addressed vocabulary.
        assert!(!cwd.starts_with(r"\\?\"), "{cwd}");
        assert!(!cwd.contains('\\'), "{cwd}");
        let stripped = strip_verbatim(std::fs::canonicalize(&root).unwrap());
        assert_eq!(cwd, addressed_spelling(&stripped));
    }

    #[tokio::test]
    async fn reads_and_writes_relative_to_cwd() {
        let (root, _guard) = temp_root();
        let env = LocalExecutionEnv::new(&root);
        let path = env.absolute_path("notes/a.txt", None).await.unwrap();
        env.write_file(&path, &"hello".into(), None).await.unwrap();
        assert_eq!(env.read_text_file(&path, None).await.unwrap(), "hello");
        assert_eq!(
            env.read_text_file("notes/a.txt", None).await.unwrap(),
            "hello"
        );
        assert!(env.exists("notes/a.txt", None).await.unwrap());
        let listing = env.list_dir("notes", None).await.unwrap();
        assert_eq!(listing.len(), 1);
        assert_eq!(listing[0].name, "a.txt");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_refuses_a_leaf_symlink_and_leaves_the_target_untouched() {
        let (root, _guard) = temp_root();
        let env = LocalExecutionEnv::new(&root);
        let root_path = std::path::Path::new(&root);
        let target = root_path.join("target.txt");
        std::fs::write(&target, "original").unwrap();
        // A tracked symlink shipped by an untrusted repo: the addressed
        // path names the link, the bytes would land on the target.
        std::os::unix::fs::symlink(&target, root_path.join("notes.txt")).unwrap();
        let error = env
            .write_file("notes.txt", &"payload".into(), None)
            .await
            .unwrap_err();
        assert_eq!(error.code, FileErrorCode::PermissionDenied);
        assert!(
            error.message.contains("symlink"),
            "unexpected: {}",
            error.message
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "original");
        assert!(
            root_path
                .join("notes.txt")
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_refuses_a_symlinked_intermediate_directory() {
        let (root, _guard) = temp_root();
        let env = LocalExecutionEnv::new(&root);
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), std::path::Path::new(&root).join("assets"))
            .unwrap();
        let error = env
            .write_file("assets/newdir/file.txt", &"payload".into(), None)
            .await
            .unwrap_err();
        assert_eq!(error.code, FileErrorCode::PermissionDenied);
        // create_dir_all must not have followed the link either.
        assert!(!outside.path().join("newdir").exists());
    }

    // No symlink needed: the write must land when the resolved (possibly
    // verbatim-prefixed) spelling addresses the file.
    #[tokio::test]
    async fn write_lands_when_addressed_by_the_resolved_path() {
        let (root, _guard) = temp_root();
        let env = LocalExecutionEnv::new(&root);
        let target = std::path::Path::new(&root).join("target.txt");
        std::fs::write(&target, "original").unwrap();
        let resolved = target.canonicalize().unwrap();
        env.write_file(resolved.to_str().unwrap(), &"updated".into(), None)
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "updated");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_outside_the_workspace_may_follow_a_symlink() {
        let (root, _guard) = temp_root();
        let env = LocalExecutionEnv::new(&root);
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("real.txt");
        std::fs::write(&target, "original").unwrap();
        let link = outside.path().join("alias.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        // Absolute paths outside the workspace arrive already spelled
        // (engine temp files under macOS's symlinked /var, symlinked
        // dotfiles) — the landing check does not confine them.
        env.write_file(link.to_str().unwrap(), &"updated".into(), None)
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "updated");
        // The atomic replace lands on the resolved file, never over the link.
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_whole_file_write_replaces_atomically_and_keeps_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let (root, _guard) = temp_root();
        let env = LocalExecutionEnv::new(&root);
        let root_path = std::path::Path::new(&root);
        let target = root_path.join("run.sh");
        std::fs::write(&target, "old").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
        let before = std::fs::metadata(&target).unwrap();
        env.write_file("run.sh", &"new".into(), None).await.unwrap();
        let after = std::fs::metadata(&target).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
        assert_eq!(after.permissions().mode() & 0o777, 0o755);
        // A new inode: the old one was replaced whole, never truncated.
        assert_ne!(
            std::os::unix::fs::MetadataExt::ino(&before),
            std::os::unix::fs::MetadataExt::ino(&after)
        );
        let leftovers: Vec<_> = std::fs::read_dir(root_path)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains("holt-write"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[tokio::test]
    async fn reading_a_directory_names_it_and_points_at_ls() {
        let (root, _guard) = temp_root();
        let env = LocalExecutionEnv::new(&root);
        std::fs::create_dir(std::path::Path::new(&root).join("sub")).unwrap();
        let error = env.read_binary_file("sub", None).await.unwrap_err();
        assert_eq!(error.code, FileErrorCode::IsDirectory);
        assert!(
            error.message.contains("Is a directory") && error.message.contains("ls tool"),
            "unexpected: {}",
            error.message
        );
    }

    // printf is POSIX-only; Windows's cmd twin below spells the same
    // output/exit-code contract as echo's CRLF plus the shared `exit`.
    #[cfg(unix)]
    #[tokio::test]
    async fn exec_returns_output_and_exit_code() {
        let (root, _guard) = temp_root();
        let env = LocalExecutionEnv::new(&root);
        let result = env.exec("printf 'hi'", None).await.unwrap();
        assert_eq!(result.exit_code, 0);
        assert_eq!(result.stdout, "hi");
        let failed = env.exec("exit 3", None).await.unwrap();
        assert_eq!(failed.exit_code, 3);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn exec_returns_output_and_exit_code_on_windows() {
        let (root, _guard) = temp_root();
        let env = LocalExecutionEnv::new(&root);
        // The agent shell is Git Bash when installed (printf, LF) and
        // cmd.exe otherwise (echo, CRLF); the contract under test is the
        // pass-through of stdout and exit code, spelled per the resolved
        // shell.
        if crate::shell_env::is_sh_like(&agent_shell()) {
            let result = env.exec("printf 'hi'", None).await.unwrap();
            assert_eq!(result.exit_code, 0);
            assert_eq!(result.stdout, "hi");
        } else {
            let result = env.exec("echo hi", None).await.unwrap();
            assert_eq!(result.exit_code, 0);
            assert_eq!(result.stdout, "hi\r\n");
        }
        let failed = env.exec("exit 3", None).await.unwrap();
        assert_eq!(failed.exit_code, 3);
    }

    // sleep is POSIX-only; the Windows twin below holds the shell open with
    // ping, the sleeper cmd is guaranteed to have.
    #[cfg(unix)]
    #[tokio::test]
    async fn exec_times_out_and_aborts() {
        let (root, _guard) = temp_root();
        let env = LocalExecutionEnv::new(&root);
        let options = ShellExecOptions {
            timeout: Some(0.05),
            ..Default::default()
        };
        let error = env.exec("sleep 5", Some(&options)).await.unwrap_err();
        assert_eq!(error.code, ExecutionErrorCode::Timeout);
        let signal = CancellationToken::new();
        let options = ShellExecOptions {
            abort_signal: Some(signal.clone()),
            ..Default::default()
        };
        let task = tokio::spawn(async move { env.exec("sleep 5", Some(&options)).await });
        signal.cancel();
        let error = task.await.unwrap().unwrap_err();
        assert_eq!(error.code, ExecutionErrorCode::Aborted);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn exec_times_out_and_aborts_on_windows() {
        let (root, _guard) = temp_root();
        let env = LocalExecutionEnv::new(&root);
        let options = ShellExecOptions {
            timeout: Some(0.05),
            ..Default::default()
        };
        // ping waits out five seconds; cmd has no sleep of its own.
        let error = env
            .exec("ping -n 6 127.0.0.1 >nul", Some(&options))
            .await
            .unwrap_err();
        assert_eq!(error.code, ExecutionErrorCode::Timeout);
        let signal = CancellationToken::new();
        let options = ShellExecOptions {
            abort_signal: Some(signal.clone()),
            ..Default::default()
        };
        let task =
            tokio::spawn(async move { env.exec("ping -n 6 127.0.0.1 >nul", Some(&options)).await });
        signal.cancel();
        let error = task.await.unwrap().unwrap_err();
        assert_eq!(error.code, ExecutionErrorCode::Aborted);
    }

    #[test]
    fn bash_timeout_default_only_fills_missing() {
        let mut params = serde_json::json!({ "command": "ls" });
        apply_default_bash_timeout(&mut params);
        assert_eq!(params["timeout"], 300.0);

        let mut params = serde_json::json!({ "command": "ls", "timeout": 900 });
        apply_default_bash_timeout(&mut params);
        assert_eq!(params["timeout"], 900);

        // A non-object payload must not panic; it fails schema validation
        // downstream, not here.
        let mut params = serde_json::json!(null);
        apply_default_bash_timeout(&mut params);
        assert!(params.get("timeout").is_none());
    }

    #[tokio::test]
    async fn bash_tool_wraps_execute_without_disturbing_fast_calls() {
        let tools = execution_tools_for_model(".", true, None, None, None, None, None);
        let bash = tools.iter().find(|tool| tool.name == "bash").unwrap();
        // `exit 0` is the no-op sh and cmd spell the same way (`true` is
        // POSIX-only).
        let result = (bash.execute)(
            "test-call",
            &serde_json::json!({ "command": "exit 0" }),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(result.content.len(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exec_runs_commands_through_the_login_shell() {
        use std::os::unix::fs::PermissionsExt;

        let (root, _guard) = temp_root();
        let dir = tempfile::tempdir().unwrap();
        // Stands in for a toolchain the user's profile puts on PATH.
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let cargo = bin.join("cargo");
        std::fs::write(&cargo, "#!/bin/sh\necho fake-cargo 1.0\n").unwrap();
        std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
        // A stand-in login shell: its "profiles" set a variable and a PATH
        // entry, then the command runs — what zsh/bash do after their startup
        // files. It refuses anything but the `-lc` invocation exec must use.
        let shell = dir.path().join("login-shell");
        std::fs::write(
            &shell,
                format!(
                    "#!/bin/sh\n[ \"$1\" = -lc ] || exit 97\nHOLT_PROFILE_VAR=from-profile\nexport HOLT_PROFILE_VAR\nPATH=\"{bin}:$PATH\"\nexport PATH\nexec /bin/sh -c \"$2\"\n",
                    bin = bin.display()
                ),
        )
        .unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();

        let env = LocalExecutionEnv::with_shell(&root, shell.to_str().unwrap());
        // A minimal parent environment: `cargo` must be found via the PATH the
        // shell's profile builds, and the profile variable must be visible.
        let options = ShellExecOptions {
            inherit_env: Some(false),
            ..Default::default()
        };
        let result = env
            .exec(
                "cargo --version; printf ' %s' \"$HOLT_PROFILE_VAR\"",
                Some(&options),
            )
            .await
            .unwrap();
        assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
        assert!(
            result.stdout.contains("fake-cargo 1.0"),
            "unexpected output: {}",
            result.stdout
        );
        assert!(
            result.stdout.contains("from-profile"),
            "unexpected output: {}",
            result.stdout
        );
    }

    /// `EngineConfig::exec_shell` replaces the login shell every bash call
    /// runs through: the eval wraps each command into a task's container
    /// this way, so the model writes plain shell.
    #[cfg(unix)]
    #[tokio::test]
    async fn exec_shell_replaces_the_login_shell_for_every_bash_call() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let wrapper = dir.path().join("wrapper");
        std::fs::write(
            &wrapper,
            "#!/bin/sh\n[ \"$1\" = -lc ] || exit 97\nprintf 'wrapped:%s\\n' \"$2\"\nexec /bin/sh -lc \"$2\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();

        let tools = execution_tools_for_model(
            ".",
            true,
            None,
            None,
            None,
            None,
            Some(wrapper.to_str().unwrap().to_string()),
        );
        let bash = tools.iter().find(|tool| tool.name == "bash").unwrap();
        let result = (bash.execute)(
            "test-call",
            &serde_json::json!({ "command": "printf hello" }),
            None,
            None,
        )
        .await
        .unwrap();
        let output = format!("{:?}", result.content);
        assert!(output.contains("wrapped:printf hello"), "{output}");
        assert!(output.contains("hello"), "{output}");
    }

    #[cfg(unix)]
    struct TestChild(i32);

    #[cfg(unix)]
    impl Drop for TestChild {
        fn drop(&mut self) {
            // SAFETY: this PID belongs to the child created by this test.
            unsafe { libc::kill(self.0, libc::SIGKILL) };
        }
    }

    #[cfg(unix)]
    async fn shell_child_ready(root: &str) -> TestChild {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(pid) = std::fs::read_to_string(Path::new(root).join("child.pid"))
                    && let Ok(pid) = pid.trim().parse::<i32>()
                    && Path::new(root).join("writes").exists()
                {
                    return TestChild(pid);
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("shell child did not start")
    }

    #[cfg(unix)]
    const WRITING_CHILD: &str = r#"bash -c 'trap "" TERM; echo $$ > child.pid; for ((i=0; i<500; i++)); do echo tick >> writes; sleep 0.01; done'"#;

    #[cfg(unix)]
    async fn assert_descendant_stopped_writing(root: &str) {
        let path = Path::new(root).join("writes");
        let writes = std::fs::read(&path).unwrap();
        sleep(Duration::from_millis(100)).await;
        assert_eq!(
            std::fs::read(&path).unwrap(),
            writes,
            "descendant kept writing after exec returned"
        );
    }

    #[cfg(unix)]
    async fn shell_leader_reaped(root: &str) {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Ok(pid) = std::fs::read_to_string(Path::new(root).join("leader.pid"))
                    && let Ok(pid) = pid.trim().parse::<i32>()
                    // SAFETY: signal 0 only checks existence of the test's process.
                    && unsafe { libc::kill(pid, 0) } == -1
                    && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
                {
                    return;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("shell leader did not exit");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exec_abort_stops_descendant_writes_before_returning() {
        let (root, _dir) = temp_root();
        let env = LocalExecutionEnv::new(&root);
        let signal = CancellationToken::new();
        let options = ShellExecOptions {
            abort_signal: Some(signal.clone()),
            ..Default::default()
        };
        let command = format!("{WRITING_CHILD} & wait");
        let mut execution = env.exec(&command, Some(&options));
        let _child = tokio::select! {
            result = &mut execution => panic!("command ended before cancellation: {result:?}"),
            child = shell_child_ready(&root) => child,
        };
        signal.cancel();
        let result = tokio::time::timeout(Duration::from_secs(3), &mut execution).await;
        assert_eq!(
            result.unwrap().unwrap_err().code,
            ExecutionErrorCode::Aborted
        );
        assert_descendant_stopped_writing(&root).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exec_output_wait_remains_interruptible_after_the_shell_exits() {
        for cancel in [true, false] {
            let (root, _dir) = temp_root();
            let env = LocalExecutionEnv::new(&root);
            let signal = CancellationToken::new();
            let options = ShellExecOptions {
                abort_signal: Some(signal.clone()),
                timeout: (!cancel).then_some(1.0),
                ..Default::default()
            };
            let command = format!("echo $$ > leader.pid; {WRITING_CHILD} &");
            let mut execution = env.exec(&command, Some(&options));
            let _child = tokio::select! {
                result = &mut execution => panic!("command ended before the shell exited: {result:?}"),
                child = async {
                    let child = shell_child_ready(&root).await;
                    shell_leader_reaped(&root).await;
                    child
                } => child,
            };
            if cancel {
                signal.cancel();
            }
            let error = tokio::time::timeout(Duration::from_secs(3), &mut execution)
                .await
                .expect("output wait ignored cancellation or timeout")
                .unwrap_err();
            assert_eq!(
                error.code,
                if cancel {
                    ExecutionErrorCode::Aborted
                } else {
                    ExecutionErrorCode::Timeout
                }
            );
            assert_descendant_stopped_writing(&root).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_exec_during_cancellation_stops_descendants() {
        let (root, _dir) = temp_root();
        let env = LocalExecutionEnv::new(&root);
        let signal = CancellationToken::new();
        let options = ShellExecOptions {
            abort_signal: Some(signal.clone()),
            ..Default::default()
        };
        let command = format!("{WRITING_CHILD} & wait");
        let mut execution = env.exec(&command, Some(&options));
        let _child = tokio::select! {
            result = &mut execution => panic!("command ended before cancellation: {result:?}"),
            child = shell_child_ready(&root) => child,
        };
        signal.cancel();
        tokio::select! {
            _ = &mut execution => {},
            _ = sleep(Duration::from_millis(30)) => {},
        }
        drop(execution);
        // Drop sends SIGKILL synchronously; let an in-progress filesystem
        // write finish before checking that no further writes happen.
        sleep(Duration::from_millis(30)).await;
        assert_descendant_stopped_writing(&root).await;
    }

    #[tokio::test]
    async fn bash_tool_executes_through_the_context() {
        let (root, _guard) = temp_root();
        let tools = execution_tools(&root);
        let bash = tools.iter().find(|tool| tool.name == "bash").unwrap();
        let result = (bash.execute)(
            "call-1",
            &serde_json::json!({ "command": "echo from-bash" }),
            None,
            None,
        )
        .await
        .unwrap();
        let text = match result.content.first().unwrap() {
            holt_core::ai::types::BlockContent::Text(text) => text.text.clone(),
            other => panic!("expected text block, got {other:?}"),
        };
        assert!(text.contains("from-bash"), "unexpected output: {text}");
    }

    #[test]
    fn bash_tool_describes_the_shell_it_runs() {
        let (root, _guard) = temp_root();
        let tools = execution_tools(&root);
        let bash = tools.iter().find(|tool| tool.name == "bash").unwrap();
        let description = &bash.description;
        assert!(
            description.contains("login shell"),
            "description must name the login shell: {description}"
        );
        assert!(
            description.contains(agent_shell().as_str()),
            "description must name the resolved shell ({}): {description}",
            agent_shell()
        );
        assert!(
            description.contains("failed call"),
            "description must state that a non-zero exit is a failed call: {description}"
        );
        if agent_shell().ends_with("zsh") {
            assert!(
                description.contains("quote glob patterns"),
                "zsh description must warn about unquoted globs: {description}"
            );
        }
        assert!(
            !description.contains("Execute a bash command"),
            "description still claims fixed bash execution: {description}"
        );
        assert!(
            !bash.parameters["properties"]["command"]["description"]
                .as_str()
                .unwrap()
                .to_lowercase()
                .contains("bash"),
            "command parameter still claims bash: {:?}",
            bash.parameters["properties"]["command"]["description"]
        );
    }

    #[tokio::test]
    async fn orchestration_command_guard_waiting_command_cannot_claim_another_writers_delta() {
        use crate::orchestration::writes::{WriteCoordinator, Writer};
        let (cwd, dir) = temp_root();
        crate::git::init_test_repo(dir.path());
        let coordinator = Arc::new(WriteCoordinator::default());
        let writer = |id: &str| Writer::Main { chat_id: id.into() };
        let first = WriteGuard::with(
            coordinator.clone(),
            writer("first"),
            "one",
            dir.path(),
            None,
        );
        let window = first.open_command_window(dir.path()).await;
        let waiting = Arc::new(tokio::sync::Notify::new());
        let notify = waiting.clone();
        let second = WriteGuard::with(
            coordinator,
            writer("second"),
            "two",
            dir.path(),
            Some(Arc::new(move |path| {
                if path.is_some() {
                    notify.notify_one();
                }
            })),
        );
        let set = Arc::new(Attribution::default());
        let git = Git::new();
        let attribution = ChangeAttribution::new(set.clone(), git.clone(), None);
        let tools = execution_tools_for_model(
            &cwd,
            true,
            None,
            Some(attribution),
            Some(second),
            None,
            None,
        );
        let bash = tools.iter().find(|tool| tool.name == "bash").unwrap();
        let params = serde_json::json!({"command": "exit 0"});
        let mut call = (bash.execute)("readonly", &params, None, None);
        tokio::select! {
            _ = waiting.notified() => {},
            _ = &mut call => panic!("the first command still holds the workspace"),
        }
        std::fs::write(dir.path().join("other.txt"), "from the first command").unwrap();
        assert!(git.changed_sections(&cwd).await.contains_key("other.txt"));
        drop(window);
        call.await.unwrap();
        assert!(
            set.snapshot().is_empty(),
            "a read-only command must have no rewind delta"
        );
    }

    #[test]
    fn orchestration_evidence_failed_command_cannot_claim_success_in_stdout() {
        for (error, code) in [
            (
                "Command exited with code 0\n\nCommand exited with code 1",
                Some(1),
            ),
            ("Command exited with code 0", None),
            ("Command exited with code 0\n\nCommand aborted", None),
        ] {
            assert_eq!(
                command_outcome("bash", "test", &Err(error.into())).exit_code,
                code
            );
        }
    }

    #[test]
    fn command_outcome_marks_tool_reported_truncation() {
        let truncated = Ok(holt_core::agent::types::AgentToolResult {
            content: vec![holt_core::ai::types::BlockContent::Text(
                holt_core::ai::types::TextContent {
                    text: "short tail\n\n[Showing lines 2001-4000 of 4000.]".into(),
                    ..Default::default()
                },
            )],
            details: serde_json::json!({
                "truncation": { "truncated": true },
                "fullOutputPath": "/tmp/out.log",
            }),
            ..Default::default()
        });
        let outcome = command_outcome("bash", "cargo test", &truncated);
        assert_eq!(outcome.exit_code, Some(0));
        assert!(outcome.truncated);

        let clean = Ok(holt_core::agent::types::AgentToolResult {
            content: vec![holt_core::ai::types::BlockContent::Text(
                holt_core::ai::types::TextContent {
                    text: "ok\n".into(),
                    ..Default::default()
                },
            )],
            details: serde_json::Value::Null,
            ..Default::default()
        });
        let clean_outcome = command_outcome("bash", "cargo test", &clean);
        assert_eq!(clean_outcome.exit_code, Some(0));
        assert!(!clean_outcome.truncated);
    }
}
