//! A minimal local terminal store backing the client-side `terminal/*`
//! handlers: spawn a command, stream its combined output, wait for exit,
//! kill, release. The engine may replace this with Holt's own shell
//! selection/process-group machinery (tech-design §3.8); the store keeps
//! the ACP-visible semantics (ids, truncation, exit status) in one place.

use std::collections::BTreeMap;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::io::AsyncReadExt as _;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

use crate::schema::{
    CreateTerminalRequest, CreateTerminalResponse, KillTerminalResponse, ReleaseTerminalResponse,
    TerminalExitStatus, TerminalId, TerminalOutputResponse, WaitForTerminalExitResponse,
};

/// Default per-terminal output cap when the agent sends none.
pub const DEFAULT_OUTPUT_LIMIT: usize = 128 * 1024;

struct Terminal {
    child: Child,
    output: Arc<Mutex<String>>,
    truncated: Arc<Mutex<bool>>,
    exit: Arc<Mutex<Option<TerminalExitStatus>>>,
}

/// In-memory set of client-side terminals keyed by ACP terminal id.
#[derive(Default)]
pub struct TerminalStore {
    terminals: Mutex<BTreeMap<String, Terminal>>,
    counter: AtomicU64,
}

fn exit_status(status: std::process::ExitStatus) -> TerminalExitStatus {
    let mut exit = TerminalExitStatus::new();
    exit.exit_code = status.code().and_then(|code| u32::try_from(code).ok());
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        if let Some(signal) = status.signal() {
            exit.signal = Some(signal.to_string());
        }
    }
    exit
}

impl TerminalStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of live terminals (released ones are gone).
    pub async fn len(&self) -> usize {
        self.terminals.lock().await.len()
    }

    pub async fn is_empty(&self) -> bool {
        self.len().await == 0
    }

    pub async fn create(
        &self,
        request: CreateTerminalRequest,
    ) -> Result<CreateTerminalResponse, String> {
        let mut command = Command::new(&request.command);
        command
            .args(&request.args)
            .envs(request.env.iter().map(|v| (&v.name, &v.value)))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(cwd) = &request.cwd {
            command.current_dir(cwd);
        }
        let mut child = command
            .spawn()
            .map_err(|e| format!("spawn {}: {e}", request.command))?;
        let limit = request
            .output_byte_limit
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(DEFAULT_OUTPUT_LIMIT);
        let output = Arc::new(Mutex::new(String::new()));
        let truncated = Arc::new(Mutex::new(false));
        let exit = Arc::new(Mutex::new(None));
        if let Some(stdout) = child.stdout.take() {
            tokio::spawn(read_into(stdout, output.clone(), truncated.clone(), limit));
        }
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(read_into(stderr, output.clone(), truncated.clone(), limit));
        }
        let id = format!("holt-term-{}", self.counter.fetch_add(1, Ordering::Relaxed));
        // wait_for_exit drives `child.wait()` under the map lock; the
        // exit slot is where its result is recorded for output polls.
        self.terminals.lock().await.insert(
            id.clone(),
            Terminal {
                child,
                output,
                truncated,
                exit,
            },
        );
        Ok(CreateTerminalResponse::new(TerminalId::new(id)))
    }

    pub async fn output(&self, terminal_id: &TerminalId) -> Result<TerminalOutputResponse, String> {
        let terminals = self.terminals.lock().await;
        let terminal = terminals
            .get(terminal_id.0.as_ref())
            .ok_or_else(|| format!("unknown terminal {}", terminal_id.0))?;
        let exit = (*terminal.exit.lock().await).clone();
        let mut response = TerminalOutputResponse::new(
            (*terminal.output.lock().await).clone(),
            *terminal.truncated.lock().await,
        );
        response.exit_status = exit;
        Ok(response)
    }

    pub async fn wait_for_exit(
        &self,
        terminal_id: &TerminalId,
    ) -> Result<WaitForTerminalExitResponse, String> {
        let mut terminals = self.terminals.lock().await;
        let terminal = terminals
            .get_mut(terminal_id.0.as_ref())
            .ok_or_else(|| format!("unknown terminal {}", terminal_id.0))?;
        if terminal.exit.lock().await.is_none() {
            let status = terminal
                .child
                .wait()
                .await
                .map_err(|e| format!("wait {}: {e}", terminal_id.0))?;
            *terminal.exit.lock().await = Some(exit_status(status));
        }
        let exit = (*terminal.exit.lock().await)
            .clone()
            .expect("just recorded");
        Ok(WaitForTerminalExitResponse::new(exit))
    }

    pub async fn kill(&self, terminal_id: &TerminalId) -> Result<KillTerminalResponse, String> {
        let mut terminals = self.terminals.lock().await;
        let terminal = terminals
            .get_mut(terminal_id.0.as_ref())
            .ok_or_else(|| format!("unknown terminal {}", terminal_id.0))?;
        terminal
            .child
            .kill()
            .await
            .map_err(|e| format!("kill {}: {e}", terminal_id.0))?;
        if terminal.exit.lock().await.is_none()
            && let Ok(status) = terminal.child.wait().await
        {
            *terminal.exit.lock().await = Some(exit_status(status));
        }
        Ok(KillTerminalResponse::new())
    }

    pub async fn release(
        &self,
        terminal_id: &TerminalId,
    ) -> Result<ReleaseTerminalResponse, String> {
        let mut terminals = self.terminals.lock().await;
        if let Some(mut terminal) = terminals.remove(terminal_id.0.as_ref()) {
            let _ = terminal.child.kill().await;
        }
        Ok(ReleaseTerminalResponse::new())
    }
}

async fn read_into<R>(
    mut reader: R,
    output: Arc<Mutex<String>>,
    truncated: Arc<Mutex<bool>>,
    limit: usize,
) where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut buffer = [0u8; 8192];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let chunk = String::from_utf8_lossy(&buffer[..n]).into_owned();
                let mut locked = output.lock().await;
                if locked.len() + chunk.len() > limit {
                    let room = limit.saturating_sub(locked.len());
                    locked.push_str(&chunk[..room.min(chunk.len())]);
                    *truncated.lock().await = true;
                } else {
                    locked.push_str(&chunk);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::EnvVariable;

    #[tokio::test]
    async fn create_output_wait_kill_release() {
        let store = TerminalStore::new();
        let created = store
            .create(CreateTerminalRequest::new("s1", "printf").args(vec!["hello".into()]))
            .await
            .unwrap();
        let exit = store.wait_for_exit(&created.terminal_id).await.unwrap();
        assert_eq!(exit.exit_status.exit_code, Some(0));
        let out = store.output(&created.terminal_id).await.unwrap();
        assert_eq!(out.output, "hello");
        store.release(&created.terminal_id).await.unwrap();
        assert!(store.is_empty().await);

        let sleeper = store
            .create(CreateTerminalRequest::new("s1", "sleep").args(vec!["30".into()]))
            .await
            .unwrap();
        store.kill(&sleeper.terminal_id).await.unwrap();
        let exit = store.wait_for_exit(&sleeper.terminal_id).await.unwrap();
        assert_ne!(exit.exit_status.exit_code, Some(0));
        let _ = EnvVariable::new("A", "B");
    }
}
