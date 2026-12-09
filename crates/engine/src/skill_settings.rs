//! Engine-owned skill-advertisement settings
//! (ADR-skill-advertisement-opt-out-is-per-skill-device-setting): one JSON
//! record in the data dir, separate from UI settings, mutated only through
//! the typed RPC surface. Manual-only and disabled names are omitted from
//! the system-prompt advertisement. Manual-only skills keep `$` and `/`
//! invocation; the UI refuses disabled invocation.

use std::path::Path;

use holt_proto::SkillSettings;

use crate::EngineError;
use crate::settings_record::SettingsRecord;

const FILE_NAME: &str = "skill-settings.json";

pub(crate) type SkillSettingsStore = SettingsRecord<SkillSettings>;

/// Normalize a save payload: trim, drop empties, dedupe, sort. Names are
/// not validated against any catalog — a skill's roots depend on the chat's
/// cwd, and a stale name for a since-removed skill is harmless.
pub(crate) fn normalize(mut names: Vec<String>) -> Vec<String> {
    names.retain(|name| !name.trim().is_empty());
    for name in &mut names {
        let trimmed = name.trim().to_string();
        *name = trimmed;
    }
    names.sort();
    names.dedup();
    names
}

pub(crate) fn load(data_dir: &Path) -> Result<SkillSettingsStore, EngineError> {
    SettingsRecord::load(data_dir, FILE_NAME)
}

/// The skills withheld from automatic advertisement. Disabled and
/// manual-only share that prompt behavior while keeping distinct invocation
/// semantics in the UI.
pub(crate) fn unadvertised(settings: SkillSettings) -> Vec<String> {
    let mut names = settings.manual_only_skills;
    names.extend(settings.disabled_skills);
    normalize(names)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(names: &[&str]) -> SkillSettings {
        SkillSettings {
            manual_only_skills: names.iter().map(|name| name.to_string()).collect(),
            disabled_skills: Vec::new(),
        }
    }

    #[test]
    fn settings_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = load(dir.path()).unwrap();
        assert_eq!(store.get(), SkillSettings::default());

        store.save(settings(&["grill-me", "tdd"])).unwrap();
        let restored = load(dir.path()).unwrap();
        assert_eq!(restored.get(), settings(&["grill-me", "tdd"]));
    }

    #[test]
    fn unadvertised_unions_manual_only_and_disabled() {
        let mut settings = settings(&["tdd"]);
        settings.disabled_skills = vec!["grill".into(), "tdd".into()];
        assert_eq!(
            unadvertised(settings),
            vec!["grill".to_string(), "tdd".to_string()]
        );
    }

    #[test]
    fn corrupt_settings_load_as_defaults_without_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        std::fs::write(&path, "{broken").unwrap();
        let store = load(dir.path()).unwrap();
        assert_eq!(store.get(), SkillSettings::default());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{broken");

        // The store keeps working: a later save repairs the file.
        store.save(settings(&["tdd"])).unwrap();
        let restored = load(dir.path()).unwrap();
        assert_eq!(restored.get(), settings(&["tdd"]));
    }

    #[test]
    fn empty_settings_file_loads_as_defaults() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(FILE_NAME), b"").unwrap();
        let store = load(dir.path()).unwrap();
        assert_eq!(store.get(), SkillSettings::default());
    }

    #[test]
    fn a_record_missing_new_fields_fills_the_defaults() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(FILE_NAME), br#"{}"#).unwrap();
        let store = load(dir.path()).unwrap();
        assert_eq!(store.get(), SkillSettings::default());
    }

    #[test]
    fn normalize_trims_dedupes_and_sorts() {
        assert_eq!(
            normalize(vec![
                "  tdd  ".into(),
                String::new(),
                "grill-me".into(),
                "tdd".into(),
                "   ".into(),
            ]),
            vec!["grill-me".to_string(), "tdd".to_string()]
        );
    }
}
