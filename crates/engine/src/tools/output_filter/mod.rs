//! Project completed tool results into History. The command, permission gate,
//! tool status and transcript are unchanged. Stats never hold user text.
mod cargo_test;
mod filters;
#[cfg(test)]
mod tests;

use std::{
    collections::HashMap,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Instant,
};

use holt_core::{
    agent::{
        harness::tools::path_utils::normalize_tool_path,
        types::{AfterToolCallFn, AfterToolCallResult},
    },
    ai::{
        types::{BlockContent, TextContent},
        utils::estimate::estimate_text_tokens,
    },
};
use holt_proto::{OutputFilterMode as Mode, OutputFilterSettings, OutputFilterState};

use crate::{EngineError, agent::ChatRuntime, settings_record::SettingsRecord};

pub(crate) struct Store {
    pub(crate) settings: SettingsRecord<OutputFilterSettings>,
    counters: Mutex<OutputFilterState>,
}

impl Store {
    pub(crate) fn load(root: &Path) -> Result<Self, EngineError> {
        Ok(Self {
            settings: SettingsRecord::load(root, "output-filter.json")?,
            counters: Mutex::default(),
        })
    }

    pub(crate) fn snapshot(&self) -> OutputFilterState {
        let mut state = self
            .counters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        state.settings = self.settings.get();
        state
    }
}

fn directory(root: &Path, chat: &str) -> Option<PathBuf> {
    (!root.as_os_str().is_empty() && crate::store::id_is_path_safe(chat))
        .then(|| root.join("tool-output").join(chat))
}

pub(crate) fn delete_chat(root: &Path, chat: &str) {
    if let Some(dir) = directory(root, chat) {
        let _ = std::fs::remove_dir_all(dir);
    }
}

// Use an identical path shape for Shadow estimates without creating any
// files or directories. Never replace a file or expose a partial recovery.
fn archive(chat: &ChatRuntime, path: &Path, text: &str) -> Option<()> {
    let _guard = chat.persistence.lock().unwrap_or_else(|e| e.into_inner());
    if chat.is_removed() {
        return None;
    }
    let dir = path.parent()?;
    std::fs::create_dir_all(dir).ok()?;
    let mut file = tempfile::NamedTempFile::new_in(dir).ok()?;
    file.write_all(text.as_bytes()).ok()?;
    file.as_file().sync_all().ok()?;
    if std::fs::read_to_string(file.path()).ok()? != text {
        return None;
    }
    file.persist_noclobber(path).ok()?;
    if crate::store::sync_dir(dir).is_err() {
        let _ = std::fs::remove_file(path);
        return None;
    }
    Some(())
}

/// One immutable mode per run. The originals bridge ToolExecutionEnd and
/// MessageEnd, which share the same loop result, without persisting them
/// inside model-facing message details.
pub(crate) struct Run {
    mode: Mode,
    store: Arc<Store>,
    dir: PathBuf,
    originals: Mutex<HashMap<String, String>>,
}

impl Run {
    pub(crate) fn start(chat: &ChatRuntime, store: Option<&Arc<Store>>) -> Option<Arc<Self>> {
        let store = store?;
        let mode = store.settings.get().mode;
        if chat.child.is_some() || mode == Mode::Off {
            return None;
        }
        let dir = directory(&chat.data_dir.canonicalize().ok()?, &chat.chat_id)?;
        if dir.to_str()?.contains(['\n', '\r']) {
            return None;
        }
        Some(Arc::new(Self {
            mode,
            store: store.clone(),
            dir,
            originals: Mutex::default(),
        }))
    }

    pub(crate) fn take(&self, id: &str) -> Option<String> {
        self.originals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id)
    }

    fn project(
        &self,
        chat: &ChatRuntime,
        kind: filters::Kind,
        text: &str,
        failed: bool,
    ) -> Option<String> {
        let started = Instant::now();
        let before = estimate_text_tokens(text);
        let candidate = kind.compact(text, failed).and_then(|body| {
            let path = self.dir.join(format!("{}.log", uuid::Uuid::new_v4()));
            let shown = super::addressed_canonical(&path);
            let next = format!("[Compact output. Use read for full output: {shown}]\n{body}");
            if next.len() >= text.len() || estimate_text_tokens(&next) >= before {
                return None;
            }
            if self.mode == Mode::On {
                archive(chat, &path, text)?;
            }
            Some(next)
        });
        let after = candidate
            .as_deref()
            .map(estimate_text_tokens)
            .unwrap_or(before);
        let mut counters = self
            .store
            .counters
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let groups = match self.mode {
            Mode::Shadow => &mut counters.shadow,
            Mode::On => &mut counters.on,
            Mode::Off => return None,
        };
        let row = groups.entry(kind.category().into()).or_default();
        row.calls += 1;
        row.matched += u64::from(candidate.is_some());
        row.original_tokens += before;
        row.output_tokens += after;
        row.elapsed_micros += started.elapsed().as_micros() as u64;
        if self.mode == Mode::Shadow {
            None
        } else {
            candidate
        }
    }

    pub(crate) fn hook(
        run: Option<Arc<Self>>,
        chat: &Arc<ChatRuntime>,
        cwd: &str,
        fallback: AfterToolCallFn,
    ) -> AfterToolCallFn {
        let Some(run) = run else { return fallback };
        let chat = chat.clone();
        // The read tool strips one mention marker, then resolves the path
        // lexically from its execution anchor (ADR-addressed-path-vocabulary).
        let readback = (run.mode == Mode::On).then(|| {
            (
                super::execution_cwd(cwd.to_owned()),
                super::addressed_canonical(&run.dir),
            )
        });
        Arc::new(move |ctx, signal| {
            if let Some((cwd, dir)) = &readback
                && ctx.tool_call.name == "read"
                && !ctx.is_error
                && let Some(path) = ctx.args["path"].as_str()
                && let Some((parent, _)) =
                    super::to_absolute(cwd, &normalize_tool_path(path)).rsplit_once('/')
                && parent == dir
            {
                run.store
                    .counters
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .readbacks += 1;
            }
            let Some(kind) = filters::classify(&ctx.tool_call.name, &ctx.args, &ctx.result.details)
            else {
                return fallback(ctx, signal);
            };
            let chat = chat.clone();
            let run = run.clone();
            Box::pin(async move {
                let [BlockContent::Text(block)] = ctx.result.content.as_slice() else {
                    return None;
                };
                let text = block.text.clone();
                let worker = run.clone();
                let (text, compact) = tokio::task::spawn_blocking(move || {
                    if signal.is_some_and(|token| token.is_cancelled()) {
                        return None;
                    }
                    let compact = worker.project(&chat, kind, &text, ctx.is_error)?;
                    Some((text, compact))
                })
                .await
                .ok()??;
                run.originals
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(ctx.tool_call.id, text);
                Some(AfterToolCallResult {
                    content: Some(vec![BlockContent::Text(TextContent {
                        text: compact,
                        ..Default::default()
                    })]),
                    ..Default::default()
                })
            })
        })
    }
}
