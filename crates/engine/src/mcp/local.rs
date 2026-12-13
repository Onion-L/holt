use std::{path::Path, process::Stdio, time::Duration};

use holt_rpc::mcp::PresetError;
use rmcp::ServiceExt;
use tempfile::TempDir;
use tokio::{
    io::AsyncReadExt,
    process::{Child, Command},
    time::{Instant, timeout, timeout_at},
};

use super::{BrowserHint, LiveServer, ProbeFailure, config, probe_connected};
use crate::shell_env;

const STARTUP_TIMEOUT: Duration = Duration::from_millis(config::DEFAULT_STARTUP_TIMEOUT_MS);
#[cfg(windows)]
const PROCESS_EXIT_WAIT: Duration = Duration::from_secs(2);
#[cfg(windows)]
const PROCESS_DROP_WAIT: Duration = Duration::from_millis(500);
#[cfg(windows)]
const CWD_REMOVE_WAIT: Duration = Duration::from_secs(1);
#[cfg(windows)]
const CWD_DROP_WAIT: Duration = Duration::from_millis(500);

fn startup_budget(installing: bool) -> Duration {
    if installing {
        Duration::from_secs(120)
    } else {
        STARTUP_TIMEOUT
    }
}

/// Launcher for local Node/npx MCP presets such as Playwright and Chrome DevTools.
pub(super) struct Launch {
    command: Command,
    cwd: TempDir,
    deadline: Instant,
    browser_hint: Option<BrowserHint>,
}

pub(super) struct Session {
    process: Option<Process>,
    cwd: Option<TempDir>,
}

impl Session {
    /// Terminate the local process tree, wait for every process holding
    /// handles in `cwd` to exit, and then remove the temporary working
    /// directory.
    pub(super) async fn shutdown(mut self) {
        if let Some(process) = self.process.take() {
            process.shutdown().await;
        }
        if let Some(cwd) = self.cwd.take() {
            close_cwd(cwd).await;
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Reap/terminate the process tree before removing `cwd`, since
        // Windows refuses to delete a directory while a child still holds it.
        drop(self.process.take());
        if let Some(cwd) = self.cwd.take() {
            #[cfg(windows)]
            close_cwd_sync(cwd);
            #[cfg(not(windows))]
            let _ = cwd.close();
        }
    }
}

struct Process {
    #[cfg(unix)]
    group: Option<crate::tools::ShellProcessGroup>,
    #[cfg(windows)]
    job: crate::tools::ShellJob,
    #[cfg(windows)]
    reaped: bool,
    child: Child,
}

impl Process {
    async fn shutdown(mut self) {
        #[cfg(unix)]
        drop(self.group.take());
        #[cfg(windows)]
        {
            self.job.terminate();
            let _ = self.child.start_kill();
            let _ = self.child.wait().await;
            wait_for_job_exit(&self.job).await;
            self.reaped = true;
        }
        #[cfg(not(windows))]
        let _ = self.child.kill().await;
    }
}

#[cfg(windows)]
impl Drop for Process {
    fn drop(&mut self) {
        if self.reaped {
            return;
        }
        self.job.terminate();
        let _ = self.child.start_kill();
        let deadline = std::time::Instant::now() + PROCESS_DROP_WAIT;
        while self.child.id().is_some() || self.job.active_processes() > 0 {
            if matches!(self.child.try_wait(), Ok(Some(_)) | Err(_))
                && self.job.active_processes() == 0
            {
                break;
            }
            if std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[cfg(windows)]
async fn wait_for_job_exit(job: &crate::tools::ShellJob) {
    let deadline = Instant::now() + PROCESS_EXIT_WAIT;
    while job.active_processes() > 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[cfg(windows)]
fn cwd_removed(path: &Path) -> bool {
    std::fs::remove_dir_all(path).is_ok() || !path.exists()
}

#[cfg(windows)]
fn begin_close_cwd(cwd: TempDir) -> Option<std::path::PathBuf> {
    let path = cwd.path().to_path_buf();
    (cwd.close().is_err() && path.exists()).then_some(path)
}

#[cfg(windows)]
async fn close_cwd(cwd: TempDir) {
    let Some(path) = begin_close_cwd(cwd) else {
        return;
    };
    let deadline = Instant::now() + CWD_REMOVE_WAIT;
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
        if cwd_removed(&path) {
            return;
        }
    }
}

#[cfg(windows)]
fn close_cwd_sync(cwd: TempDir) {
    let Some(path) = begin_close_cwd(cwd) else {
        return;
    };
    let deadline = std::time::Instant::now() + CWD_DROP_WAIT;
    while std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
        if cwd_removed(&path) {
            return;
        }
    }
}

#[cfg(not(windows))]
async fn close_cwd(cwd: TempDir) {
    let _ = cwd.close();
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
        group: Some(crate::tools::ShellProcessGroup::untracked(&child)),
        #[cfg(windows)]
        job: crate::tools::ShellJob::assign(&child),
        #[cfg(windows)]
        reaped: false,
        child,
    })
}

async fn check_node(mut command: Command, min: (u8, u8)) -> Result<(), PresetError> {
    let failed = PresetError::NodeExecutionFailed;
    let mut process = spawn(command.arg("--version").stdin(Stdio::null())).map_err(|_| failed)?;
    let mut stdout = process.child.stdout.take().ok_or(failed)?.take(128);
    let mut version = Vec::new();
    stdout.read_to_end(&mut version).await.map_err(|_| failed)?;
    if version.len() == 128 {
        process.shutdown().await;
        return Err(failed);
    }
    let status = process.child.wait().await.map_err(|_| failed)?;
    #[cfg(windows)]
    {
        wait_for_job_exit(&process.job).await;
        process.reaped = true;
    }
    if !status.success() {
        return Err(failed);
    }
    let invalid = PresetError::InvalidNodeVersion;
    let version = std::str::from_utf8(&version).map_err(|_| invalid)?.trim();
    let mut parts = version.strip_prefix('v').ok_or(invalid)?.split('.');
    let mut number = || {
        parts
            .next()
            .filter(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|part| part.parse::<u32>().ok())
            .ok_or(invalid)
    };
    let major = number()?;
    let minor = number()?;
    let _patch = number()?;
    if parts.next().is_some() {
        return Err(invalid);
    }
    if (major, minor) < (u32::from(min.0), u32::from(min.1)) {
        return Err(PresetError::NodeTooOld);
    }
    Ok(())
}

impl Launch {
    pub(super) async fn check(
        command: &str,
        args: &[&str],
        env: &[(&str, &str)],
        node_min: (u8, u8),
        browser_hint: Option<BrowserHint>,
        installing: bool,
    ) -> Result<Self, PresetError> {
        let deadline = Instant::now() + startup_budget(installing);
        let mut launch = timeout(STARTUP_TIMEOUT, async {
            let path = shell_env::fresh_login_path()
                .await
                .or_else(|| std::env::var("PATH").ok());
            Self::prepare(
                command,
                args,
                env,
                node_min,
                path.unwrap_or_default(),
                deadline,
            )
            .await
        })
        .await
        .map_err(|_| PresetError::Timeout)??;
        launch.browser_hint = browser_hint;
        Ok(launch)
    }

    async fn prepare(
        command: &str,
        args: &[&str],
        extra_env: &[(&str, &str)],
        node_min: (u8, u8),
        path: String,
        deadline: Instant,
    ) -> Result<Self, PresetError> {
        let node = shell_env::resolve_command("node", &path).ok_or(PresetError::MissingRuntime)?;
        let cwd = tempfile::tempdir().map_err(|_| PresetError::ConnectionFailed)?;
        let env = config::local_env(path.clone(), extra_env);
        let clean_command = |executable: &Path| {
            let mut child = Command::new(executable);
            child
                .current_dir(cwd.path())
                .env_clear()
                .envs(&env)
                .env("NPM_CONFIG_USERCONFIG", cwd.path().join(".holt-npmrc"));
            child
        };
        check_node(clean_command(&node), node_min).await?;
        let npx = shell_env::resolve_command(command, &path).ok_or(PresetError::MissingNpx)?;
        let mut command = clean_command(&npx);
        command.args(args).stdin(Stdio::piped());
        Ok(Self {
            command,
            cwd,
            deadline,
            browser_hint: None,
        })
    }

    pub(super) async fn connect(mut self) -> Result<LiveServer, PresetError> {
        if Instant::now() >= self.deadline {
            return Err(PresetError::Timeout);
        }
        let failed = PresetError::NpxExecutionFailed;
        let mut process = spawn(&mut self.command).map_err(|_| failed)?;
        let stdout = process.child.stdout.take();
        let stdin = process.child.stdin.take();
        let session = Session {
            process: Some(process),
            cwd: Some(self.cwd),
        };
        let (Some(stdout), Some(stdin)) = (stdout, stdin) else {
            session.shutdown().await;
            return Err(failed);
        };
        let service = match timeout_at(self.deadline, ().serve((stdout, stdin))).await {
            Ok(Ok(service)) => service,
            Ok(Err(_)) => {
                session.shutdown().await;
                return Err(failed);
            }
            Err(_) => {
                session.shutdown().await;
                return Err(PresetError::Timeout);
            }
        };
        Ok(LiveServer {
            service,
            preset_http: None,
            tool_timeout: Duration::from_millis(config::DEFAULT_TOOL_TIMEOUT_MS),
            _local: Some(session),
            browser_hint: self.browser_hint,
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

#[cfg(test)]
mod tests;
