//! Sticky composer defaults — the new-chat "remember my last picks" store
//! (holt parity: localStorage `holt.composer.defaults:v1`, defaults.ts).
//!
//! A small JSON file beside `ui-settings.json` (that file is the shell's and
//! is saved debounced from its own boot-time copy, so the composer keeps its
//! own file rather than racing it): last provider, last model per provider
//! (id + label, so the chip names the pick before the model list loads),
//! and last reasoning level. Written synchronously on every pick (picks are
//! rare); corrupt or missing files fall back to defaults.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use holt_proto::{AgentRef, ReasoningLevel};

const FILE_NAME: &str = "composer-defaults.json";

/// Remembered model per provider — id plus display label, mirroring holt's
/// `modelByProvider` storing the full `Model` object "so the pill never flashes
/// a raw id or 'Default'".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RememberedModel {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ComposerDefaults {
    /// Last provider picked on the new-chat canvas.
    pub provider: Option<String>,
    /// Last model picked, per provider (restored on provider switch).
    pub model_by_provider: HashMap<String, RememberedModel>,
    /// Last reasoning level picked (global, like holt's `reasoning` key).
    pub reasoning: Option<ReasoningLevel>,
    /// Every model label ever seen (id → label), fed from catalog loads.
    /// The chip's fallback while a provider's list is still loading — a
    /// session whose configured model differs from the remembered pick
    /// would otherwise flash the raw id on switch.
    pub model_labels: HashMap<String, String>,
    /// Last project picked for new sessions (the Home space included —
    /// ADR-home-space-for-project-less-chats's "Work outside a project").
    pub project: Option<String>,
    /// Last Agent picked on the new-chat canvas. Absent (every
    /// pre-external-Agents file) reads back as the Holt Agent — the
    /// remembered pick is only a picker seed, never a chat default:
    /// an existing chat's own config always wins over this memory.
    pub agent: Option<AgentRef>,
}

impl ComposerDefaults {
    /// Load from `{data_dir}/composer-defaults.json`; defaults on any failure.
    pub fn load(data_dir: &Path) -> Self {
        match std::fs::read_to_string(Self::path(data_dir)) {
            Ok(text) => match serde_json::from_str::<ComposerDefaults>(&text) {
                Ok(defaults) => defaults,
                Err(err) => {
                    tracing::warn!(error = %err, "composer-defaults corrupt; using defaults");
                    Self::default()
                }
            },
            Err(_) => Self::default(),
        }
    }

    /// Write atomically (temp file + rename) so a crash mid-write never corrupts.
    #[allow(clippy::disallowed_methods, reason = "UI-owned preference file")]
    pub fn save(&self, data_dir: &Path) -> io::Result<()> {
        std::fs::create_dir_all(data_dir)?;
        let path = Self::path(data_dir);
        let tmp = path.with_extension("json.tmp");
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        std::fs::write(&tmp, json)?;
        std::fs::rename(&tmp, &path)
    }

    pub fn path(data_dir: &Path) -> PathBuf {
        data_dir.join(FILE_NAME)
    }

    /// The remembered model for a provider, if any.
    pub fn model_for(&self, provider: &str) -> Option<&RememberedModel> {
        self.model_by_provider.get(provider)
    }

    /// Remember a pick (holt `saveDefaults({ provider, modelByProvider })`).
    pub fn remember_model(&mut self, provider: String, id: String, label: String) {
        self.provider = Some(provider.clone());
        self.model_by_provider
            .insert(provider, RememberedModel { id, label });
    }

    /// The cached display label for a model id, if ever seen.
    pub fn label_for(&self, id: &str) -> Option<&str> {
        self.model_labels.get(id).map(String::as_str)
    }

    /// Merge a loaded catalog into the label cache. Returns whether anything
    /// changed (callers only save when it did).
    pub fn remember_labels<'a>(
        &mut self,
        models: impl Iterator<Item = (&'a str, &'a str)>,
    ) -> bool {
        let mut changed = false;
        for (id, label) in models {
            if self.model_labels.get(id).map(String::as_str) != Some(label) {
                self.model_labels.insert(id.to_string(), label.to_string());
                changed = true;
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let mut defaults = ComposerDefaults {
            provider: Some("anthropic".into()),
            reasoning: Some(ReasoningLevel::XHigh),
            ..Default::default()
        };
        defaults.remember_model(
            "anthropic".into(),
            "claude-fable-5".into(),
            "Fable 5".into(),
        );
        defaults.remember_model("openai".into(), "gpt-5.2-codex".into(), "GPT-5.2".into());
        defaults.save(dir.path()).unwrap();
        let loaded = ComposerDefaults::load(dir.path());
        assert_eq!(loaded, defaults);
        assert_eq!(
            loaded.model_for("anthropic").map(|m| &*m.label),
            Some("Fable 5")
        );
    }

    #[test]
    fn missing_and_corrupt_files_yield_defaults() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            ComposerDefaults::load(dir.path()),
            ComposerDefaults::default()
        );
        std::fs::write(ComposerDefaults::path(dir.path()), "{nope").unwrap();
        assert_eq!(
            ComposerDefaults::load(dir.path()),
            ComposerDefaults::default()
        );
    }

    #[test]
    fn remember_model_updates_provider_and_row() {
        let mut defaults = ComposerDefaults::default();
        defaults.remember_model("openai".into(), "m1".into(), "One".into());
        defaults.remember_model("openai".into(), "m2".into(), "Two".into());
        assert_eq!(defaults.provider.as_deref(), Some("openai"));
        assert_eq!(defaults.model_for("openai").map(|m| &*m.id), Some("m2"));
        assert!(defaults.model_for("anthropic").is_none());
    }
}
