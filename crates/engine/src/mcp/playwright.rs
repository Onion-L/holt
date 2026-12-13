use std::{path::Path, process::Stdio, time::Duration};

use holt_rpc::mcp::PresetError;
use rmcp::ServiceExt;
use tempfile::TempDir;
use tokio::{
    io::AsyncReadExt,
    process::{Child, Command},
    time::{Instant, timeout, timeout_at},
};

use super::{LiveServer, ProbeFailure, config, probe_connected};
use crate::shell_env;

const STARTUP_TIMEOUT: Duration = Duration::from_millis(config::DEFAULT_STARTUP_TIMEOUT_MS);

fn startup_budget(installing: bool) -> Duration {
    if installing {
        Duration::from_secs(120)
    } else {
        STARTUP_TIMEOUT
    }
}

pub(super) struct Launch {
    command: Command,
    cwd: TempDir,
    deadline: Instant,
}

pub(super) struct Session {
    _process: Process,
    _cwd: TempDir,
}

struct Process {
    #[cfg(unix)]
    _group: crate::tools::ShellProcessGroup,
    #[cfg(windows)]
    _job: crate::tools::ShellJob,
    child: Child,
}

fn spawn(command: &mut Command) -> std::io::Result<Process> {
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(windows)]
    command.creation_flags(shell_env::CREATE_NO_WINDOW);
    let child = command
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(Process {
        #[cfg(unix)]
        _group: crate::tools::ShellProcessGroup::untracked(&child),
        #[cfg(windows)]
        _job: crate::tools::ShellJob::assign(&child),
        child,
    })
}

async fn check_node(mut command: Command) -> Result<(), PresetError> {
    let failed = PresetError::NodeExecutionFailed;
    let mut process = spawn(command.arg("--version").stdin(Stdio::null())).map_err(|_| failed)?;
    let mut stdout = process.child.stdout.take().ok_or(failed)?.take(128);
    let mut version = Vec::new();
    stdout.read_to_end(&mut version).await.map_err(|_| failed)?;
    if version.len() == 128 || !process.child.wait().await.map_err(|_| failed)?.success() {
        return Err(failed);
    }
    let invalid = PresetError::InvalidNodeVersion;
    let version = std::str::from_utf8(&version).map_err(|_| invalid)?.trim();
    let mut parts = version.strip_prefix('v').ok_or(invalid)?.split('.');
    let mut number = || {
        parts
            .next()
            .filter(|part| part.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|part| part.parse::<u32>().ok())
            .ok_or(invalid)
    };
    let major = number()?;
    number()?;
    number()?;
    if parts.next().is_some() {
        return Err(invalid);
    }
    if major < 20 {
        return Err(PresetError::NodeTooOld);
    }
    Ok(())
}

impl Launch {
    pub(super) async fn check(
        command: &str,
        args: &[&str],
        installing: bool,
    ) -> Result<Self, PresetError> {
        let deadline = Instant::now() + startup_budget(installing);
        timeout(STARTUP_TIMEOUT, async {
            let path = shell_env::fresh_login_path()
                .await
                .or_else(|| std::env::var("PATH").ok());
            Self::prepare(command, args, path.unwrap_or_default(), deadline).await
        })
        .await
        .map_err(|_| PresetError::Timeout)?
    }

    async fn prepare(
        command: &str,
        args: &[&str],
        path: String,
        deadline: Instant,
    ) -> Result<Self, PresetError> {
        let node = shell_env::resolve_command("node", &path).ok_or(PresetError::MissingRuntime)?;
        let cwd = tempfile::tempdir().map_err(|_| PresetError::ConnectionFailed)?;
        let env = config::playwright_env(path.clone());
        let clean_command = |executable: &Path| {
            let mut child = Command::new(executable);
            child
                .current_dir(cwd.path())
                .env_clear()
                .envs(&env)
                .env("NPM_CONFIG_USERCONFIG", cwd.path().join(".holt-npmrc"));
            child
        };
        check_node(clean_command(&node)).await?;
        let npx = shell_env::resolve_command(command, &path).ok_or(PresetError::MissingNpx)?;
        let mut command = clean_command(&npx);
        command.args(args).stdin(Stdio::piped());
        Ok(Self {
            command,
            cwd,
            deadline,
        })
    }

    pub(super) async fn connect(mut self) -> Result<LiveServer, PresetError> {
        if Instant::now() >= self.deadline {
            return Err(PresetError::Timeout);
        }
        let failed = PresetError::NpxExecutionFailed;
        let mut process = spawn(&mut self.command).map_err(|_| failed)?;
        let stdout = process.child.stdout.take().ok_or(failed)?;
        let stdin = process.child.stdin.take().ok_or(failed)?;
        let service = timeout_at(self.deadline, ().serve((stdout, stdin)))
            .await
            .map_err(|_| PresetError::Timeout)?
            .map_err(|_| failed)?;
        Ok(LiveServer {
            service,
            preset_http: None,
            tool_timeout: Duration::from_millis(config::DEFAULT_TOOL_TIMEOUT_MS),
            playwright: Some(Session {
                _process: process,
                _cwd: self.cwd,
            }),
        })
    }

    pub(super) async fn probe(self) -> Result<Vec<String>, PresetError> {
        let deadline = self.deadline;
        let connection = self.connect().await?;
        timeout_at(deadline, probe_connected(connection, STARTUP_TIMEOUT))
            .await
            .map_err(|_| PresetError::Timeout)?
            .map_err(|error| match error {
                ProbeFailure::Timeout => PresetError::Timeout,
                ProbeFailure::InvalidName(_) => PresetError::InvalidToolName,
                ProbeFailure::Service(_) => PresetError::ConnectionFailed,
            })
    }
}

pub(super) const BROWSER_REPAIR: &str = "Playwright could not start its browser. Check that Chrome is installed and can start, or use Playwright’s browser_install tool with user approval, then retry.";

pub(super) fn browser_launch_failed(error: &str) -> bool {
    let message = error.to_ascii_lowercase();
    [
        "browsertype.launch",
        "executable doesn't exist",
        "browser is not installed",
        "browser_install",
        "failed to launch browser",
        "chromium distribution",
        "failed to launch the browser",
        "browser executable not found",
    ]
    .iter()
    .any(|marker| message.contains(marker))
}

#[cfg(test)]
mod tests;
