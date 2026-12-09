//! File helpers for the client-side `fs/*` handlers. The engine's handler
//! authorizes and records before/after bytes around these primitives
//! (tech-design §3.8); the write itself is atomic (temp file in the same
//! directory + rename) so a crashed client never leaves a torn file the
//! agent then reads back as truth.

use std::io::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Reads a text file, applying ACP's 1-based `line`/`limit` windowing when
/// the agent asked for a slice.
pub fn read_text_file(
    path: &Path,
    line: Option<u32>,
    limit: Option<u32>,
) -> Result<String, String> {
    let content = std::fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let text = String::from_utf8_lossy(&content).into_owned();
    let (Some(start), _) = (line, limit) else {
        return Ok(text);
    };
    let start = start.saturating_sub(1) as usize;
    let lines: Vec<&str> = text.lines().collect();
    let end = match limit {
        Some(limit) => (start + limit as usize).min(lines.len()),
        None => lines.len(),
    };
    if start >= lines.len() {
        return Ok(String::new());
    }
    Ok(lines[start..end].join("\n"))
}

/// Atomically replaces `path` with `content`, creating parent directories
/// when missing (the agent asked for this exact path).
pub fn write_text_file_atomic(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let temp = dir.join(format!(
        ".holt-acp-{}-{}.tmp",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let write = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create(&temp)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, path)
    })();
    if let Err(error) = write {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("write {}: {error}", path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_replaces_and_read_windows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/file.txt");
        write_text_file_atomic(&path, "one\ntwo\nthree\n").unwrap();
        assert_eq!(
            read_text_file(&path, None, None).unwrap(),
            "one\ntwo\nthree\n"
        );
        assert_eq!(read_text_file(&path, Some(2), Some(1)).unwrap(), "two");
        write_text_file_atomic(&path, "next").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "next");
        // No temp litter survives a successful write.
        let litter: Vec<_> = std::fs::read_dir(dir.path().join("sub"))
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert_eq!(litter.len(), 1);
    }
}
