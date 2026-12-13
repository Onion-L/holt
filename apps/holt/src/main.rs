//! holt — the desktop shell. Headed only: the window embeds the backend
//! in-process over the memory RPC transport. There is no daemon, no CLI, no
//! cloud — the backend slot lives in `holt-engine` (currently a stub).

// The release binary is a GUI app: no console host window beside it. Debug
// builds keep the console — `cargo run -p holt` is the documented dev loop,
// and its stdout logging relies on it.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

/// mimalloc: system malloc (macOS libmalloc especially) never returns the
/// streaming churn's high-water pages, so transient allocation became
/// permanent RSS.
#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> anyhow::Result<()> {
    // A headed app launched from Finder has no visible stdout — mirror logging
    // to {data_dir}/logs. One file per launch, previous launch kept as `.old`.
    // `usvg::text` logs a WARN per text chunk per rasterization when a mermaid
    // diagram's font falls back — pure noise once the text renders.
    // `html5ever` WARNs "foster parenting not implemented" per misplaced table
    // child while web_fetch parses a page; it does foster-parent them.
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        "info,loro_internal=warn,loro=warn,usvg::text=off,html5ever=error".into()
    });
    use tracing_subscriber::util::SubscriberInitExt;
    log_subscriber(filter, std::io::stdout, open_log_file("headed")).init();

    // Optional positional argument: a holt:// conversation URL from the OS.
    let initial_url = std::env::args().nth(1);
    holt_ui::run_app(holt_ui::UiConfig {
        data_dir: data_dir(),
        initial_url,
    });
    Ok(())
}

fn log_subscriber(
    filter: tracing_subscriber::EnvFilter,
    console: impl for<'a> tracing_subscriber::fmt::MakeWriter<'a> + Send + Sync + 'static,
    file: Option<std::fs::File>,
) -> impl tracing::Subscriber + Send + Sync {
    use tracing_subscriber::layer::SubscriberExt;
    let file = file.map(|file| {
        tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(std::sync::Arc::new(file))
    });
    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer().with_writer(console))
        .with(file)
        .with(tracing_subscriber::filter::filter_fn(|metadata| {
            !metadata.target().starts_with("rmcp::transport::auth")
        }))
}

#[test]
fn mcp_auth_log_is_filtered_for_both_sinks_even_with_explicit_trace() {
    use std::io::{Read, Seek};
    let console = tempfile::tempfile().unwrap();
    let file = tempfile::tempfile().unwrap();
    let subscriber = log_subscriber(
        "trace,rmcp::transport::auth=trace".into(),
        console.try_clone().unwrap(),
        Some(file.try_clone().unwrap()),
    );
    tracing::subscriber::with_default(subscriber, || {
        tracing::debug!(target: "rmcp::transport::auth", "start exchange code for token: PRIVATE_CODE");
        tracing::warn!(target: "rmcp::transport::auth", "exchange token result: PRIVATE_TOKEN");
        tracing::trace!(target: "rmcp::transport::auth::enterprise", "PRIVATE_BODY");
        tracing::trace!(target: "holt::mcp", "normal event");
    });
    for mut sink in [console, file] {
        sink.rewind().unwrap();
        let mut text = String::new();
        sink.read_to_string(&mut text).unwrap();
        assert!(text.contains("normal event"));
        assert!(!text.contains("PRIVATE"));
    }
}

/// `HOLT_DATA_DIR` override, else an environment-specific default.
fn data_dir() -> std::path::PathBuf {
    std::env::var_os("HOLT_DATA_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(default_data_dir)
}

fn default_data_dir() -> std::path::PathBuf {
    // `home_dir` reads HOME on unix and USERPROFILE on Windows — a bare
    // HOME expect() panicked on launch where HOME does not exist.
    let home = std::env::home_dir().expect("could not locate the user's home directory");
    // Keep a locally launched debug build isolated from an installed release
    // app. Both may run at the same time during development.
    #[cfg(debug_assertions)]
    {
        home.join(".holt-dev")
    }
    #[cfg(not(debug_assertions))]
    {
        home.join(".holt")
    }
}

/// `{data_dir}/logs/holt-{mode}.log`, previous launch preserved as `.old`.
///
/// The returned file holds an exclusive `flock` for the process lifetime:
/// rotate-on-launch is only safe when nothing is still WRITING the current
/// file. A launch that finds the canonical file locked logs to
/// `holt-{mode}.{pid}.log` instead; the next lock-holding launch sweeps
/// pid-suffixed files older than a week.
fn open_log_file(mode: &str) -> Option<std::fs::File> {
    let dir = data_dir().join("logs");
    open_log_file_in(&dir, mode)
}

/// Dir-parameterized body of [`open_log_file`] (unit-testable without env).
fn open_log_file_in(dir: &std::path::Path, mode: &str) -> Option<std::fs::File> {
    std::fs::create_dir_all(dir).ok()?;
    let path = dir.join(format!("holt-{mode}.log"));
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        // Probe the CURRENT inode for a live writer before touching it.
        let preexisting = path.exists();
        let existing = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .ok()?;
        // SAFETY: `existing` owns the fd for the call; `flock` only changes
        // that fd's lock state.
        let rc = unsafe { libc::flock(existing.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            // A live process owns the canonical log — leave it alone.
            return std::fs::File::create(
                dir.join(format!("holt-{mode}.{}.log", std::process::id())),
            )
            .ok();
        }
        // No live writer: rotate, create fresh, and lock it as ours. (The
        // probe's flock dies with `existing`; a first-ever launch has nothing
        // to rotate — the probe itself created the empty file.)
        drop(existing);
        if preexisting {
            let _ = std::fs::rename(&path, dir.join(format!("holt-{mode}.log.old")));
        }
        let file = std::fs::File::create(&path).ok()?;
        // SAFETY: `file` owns the fd and outlives every later log write;
        // the lock is held until process exit.
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        sweep_stale_pid_logs(dir, mode);
        Some(file)
    }
    #[cfg(not(unix))]
    {
        let _ = std::fs::rename(&path, dir.join(format!("holt-{mode}.log.old")));
        std::fs::File::create(&path).ok()
    }
}

#[cfg(all(test, unix))]
mod log_file_tests {
    use super::open_log_file_in;

    #[test]
    fn second_launch_never_rotates_a_live_processes_log() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        // First launch owns the canonical file and keeps writing.
        let first = open_log_file_in(dir, "headed").expect("first log");
        assert!(dir.join("holt-headed.log").is_file());
        // Second launch while the first is alive: canonical file untouched,
        // pid-suffixed overflow file instead.
        let second = open_log_file_in(dir, "headed").expect("second log");
        let pid_path = dir.join(format!("holt-headed.{}.log", std::process::id()));
        assert!(pid_path.is_file(), "expected pid-suffixed overflow log");
        assert!(
            !dir.join("holt-headed.log.old").exists(),
            "live canonical log must not be rotated away"
        );
        drop(second);
        // After the owner exits, a fresh launch rotates normally.
        drop(first);
        let third = open_log_file_in(dir, "headed").expect("third log");
        assert!(
            dir.join("holt-headed.log.old").is_file(),
            "rotation resumes"
        );
        drop(third);
    }
}

/// Delete `holt-{mode}.{pid}.log` overflow files older than a week — they
/// only exist when a second instance raced a live one for the canonical log.
#[cfg(unix)]
fn sweep_stale_pid_logs(dir: &std::path::Path, mode: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let prefix = format!("holt-{mode}.");
    let week = std::time::Duration::from_secs(7 * 24 * 60 * 60);
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(middle) = name
            .strip_prefix(&prefix)
            .and_then(|rest| rest.strip_suffix(".log"))
        else {
            continue;
        };
        if !middle.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > week);
        if stale {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}
