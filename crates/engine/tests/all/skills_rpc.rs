//! Handle-seam tests for the skills capability (ADR-skills-referenced-in-place-from-standard-roots): a real engine
//! assembled on a temp data dir with temp directories standing in for the
//! three skill roots — project (via the `cwd` param), personal (pinned
//! through `EngineConfig`), holt (`<data_dir>/skills`) — driven through the
//! `RpcService` trait exactly as the UI drives it. The scans are fresh per
//! call, so entries can appear and disappear mid-test without rebuilds.

use holt_engine::{EngineConfig, LocalEngine};
use holt_proto::{SkillListing, SkillRoot, SkillSettings, SkillSettingsState};
use holt_rpc::{RpcReply, RpcService, methods};
use tempfile::TempDir;

struct Fixture {
    /// Stands in for the chat's working directory; its
    /// `.agents/skills` is the project root.
    project_dir: TempDir,
    /// The personal skill root override.
    personal_dir: TempDir,
    /// The engine's own data dir; `skills/` under it is the holt root.
    data_dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        Self {
            project_dir: TempDir::new().unwrap(),
            personal_dir: TempDir::new().unwrap(),
            data_dir: TempDir::new().unwrap(),
        }
    }

    fn engine(&self) -> LocalEngine {
        LocalEngine::assemble(&EngineConfig {
            data_dir: self.data_dir.path().to_path_buf(),
            personal_skills_dir: Some(self.personal_dir.path().to_path_buf()),
            stream_fn: None,
            search_backend_resolver: None,
            clock: None,
            exec_shell: None,
        })
        .unwrap()
    }

    fn cwd(&self) -> String {
        self.project_dir.path().display().to_string()
    }

    async fn list(&self, engine: &LocalEngine) -> SkillListing {
        let RpcReply::Value(value) = engine
            .handle(
                methods::LIST_SKILLS,
                serde_json::json!({ "cwd": self.cwd() }),
            )
            .await
            .unwrap()
        else {
            panic!("ListSkills did not return a value");
        };
        serde_json::from_value(value).unwrap()
    }
}

/// Write a valid skill directory (`<name>/SKILL.md`) under `root` and
/// return the SKILL.md path in the addressed spelling the listing serves.
fn skill(root: &std::path::Path, name: &str, description: &str) -> String {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("SKILL.md");
    std::fs::write(
        &file,
        format!("---\nname: {name}\ndescription: {description}\n---\n# {name}\n"),
    )
    .unwrap();
    file.display().to_string().replace('\\', "/")
}

/// Write a `SKILL.md` with arbitrary frontmatter under `<root>/<dir-name>`,
/// in the addressed spelling the loader's diagnostics serve.
fn raw_skill(root: &std::path::Path, dir_name: &str, frontmatter: &str) -> String {
    let dir = root.join(dir_name);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("SKILL.md");
    std::fs::write(&file, format!("---\n{frontmatter}---\nbody\n")).unwrap();
    file.display().to_string().replace('\\', "/")
}

fn project_root(fixture: &Fixture) -> std::path::PathBuf {
    fixture.project_dir.path().join(".agents").join("skills")
}

fn holt_root(fixture: &Fixture) -> std::path::PathBuf {
    fixture.data_dir.path().join("skills")
}

#[tokio::test]
async fn list_skills_discovers_all_three_roots_fresh_per_call() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    let engine = &engine;

    // Fresh machine: no root exists, the catalog is empty, not an error.
    assert_eq!(fixture.list(engine).await, SkillListing::default());

    let project_file = skill(&project_root(&fixture), "project-tool", "From the project.");
    let personal_file = skill(
        fixture.personal_dir.path(),
        "personal-tool",
        "From personal.",
    );
    let holt_file = skill(&holt_root(&fixture), "holt-tool", "From holt.");

    let listing = fixture.list(engine).await;
    let by_name: Vec<(String, SkillRoot)> = listing
        .skills
        .iter()
        .map(|entry| (entry.name.clone(), entry.root))
        .collect();
    assert_eq!(
        by_name,
        vec![
            ("project-tool".into(), SkillRoot::Project),
            ("personal-tool".into(), SkillRoot::Personal),
            ("holt-tool".into(), SkillRoot::Holt),
        ]
    );
    let files: Vec<&str> = listing.skills.iter().map(|e| e.file.as_str()).collect();
    assert_eq!(files, vec![project_file, personal_file, holt_file]);
    assert!(
        listing
            .skills
            .iter()
            .all(|entry| !entry.disable_model_invocation)
    );

    // A skill dropped in after the first call is picked up by the next one —
    // the filesystem is the registry, there is no cache.
    skill(fixture.personal_dir.path(), "late-arrival", "Added later.");
    let listing = fixture.list(engine).await;
    assert!(
        listing
            .skills
            .iter()
            .any(|entry| entry.name == "late-arrival")
    );
}

#[tokio::test]
async fn nearest_root_wins_and_losers_name_the_winner() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    let engine = &engine;

    // personal beats holt.
    skill(
        fixture.personal_dir.path(),
        "shared",
        "Personal definition.",
    );
    skill(&holt_root(&fixture), "shared", "Holt definition.");
    let listing = fixture.list(engine).await;
    assert_eq!(listing.skills.len(), 1);
    assert_eq!(listing.skills[0].root, SkillRoot::Personal);
    assert_eq!(listing.shadowed.len(), 1);
    assert_eq!(listing.shadowed[0].root, SkillRoot::Holt);
    assert_eq!(listing.shadowed[0].shadowed_by, SkillRoot::Personal);

    // …and project beats both.
    let project_file = skill(&project_root(&fixture), "shared", "Project definition.");
    let listing = fixture.list(engine).await;
    assert_eq!(listing.skills.len(), 1);
    assert_eq!(listing.skills[0].file, project_file);
    let losers: Vec<SkillRoot> = listing.shadowed.iter().map(|e| e.root).collect();
    assert_eq!(losers, vec![SkillRoot::Personal, SkillRoot::Holt]);
    assert!(
        listing
            .shadowed
            .iter()
            .all(|entry| entry.shadowed_by == SkillRoot::Project)
    );
}

#[tokio::test]
async fn invalid_skills_carry_loader_diagnostics_and_stay_uninvocable() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    let engine = &engine;

    let mismatched = raw_skill(
        fixture.personal_dir.path(),
        "actual-dir",
        "name: wrong-name\ndescription: fine.\n",
    );
    let undescribed = raw_skill(
        fixture.personal_dir.path(),
        "no-description",
        "name: no-description\n",
    );

    let listing = fixture.list(engine).await;
    assert_eq!(listing.skills, vec![]);
    assert_eq!(listing.shadowed, vec![]);
    assert_eq!(listing.invalid.len(), 2);
    let mismatch = listing
        .invalid
        .iter()
        .find(|entry| entry.file == mismatched)
        .expect("mismatched-name entry missing");
    assert_eq!(mismatch.name.as_deref(), Some("wrong-name"));
    assert_eq!(mismatch.root, SkillRoot::Personal);
    assert!(mismatch.message.contains("does not match parent directory"));
    let undescribed = listing
        .invalid
        .iter()
        .find(|entry| entry.file == undescribed)
        .expect("missing-description entry missing");
    assert!(undescribed.message.contains("description is required"));
}

#[tokio::test]
async fn ignore_files_keep_entries_out_of_the_catalog() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    let engine = &engine;

    let root = fixture.personal_dir.path();
    skill(root, "kept", "Kept.");
    skill(root, "drafts", "A draft.");
    std::fs::write(root.join(".gitignore"), "drafts/\n").unwrap();

    let listing = fixture.list(engine).await;
    assert_eq!(
        listing
            .skills
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>(),
        vec!["kept"]
    );
    assert_eq!(listing.invalid, vec![]);
}

/// The skill-advertisement settings (ADR-skill-advertisement-opt-out-is-per-skill-device-setting) over the real
/// engine: a fresh machine reads the defaults, a save normalizes and
/// persists, and the record survives a fresh assemble on the same data dir.
#[tokio::test]
async fn skill_settings_round_trip_through_the_real_engine_and_a_restart() {
    let fixture = Fixture::new();
    let engine = fixture.engine();

    // Fresh machine (or one that booted before the record existed): the
    // defaults, an empty list — never an error.
    let state = skill_settings_get(&engine).await;
    assert_eq!(state.settings, SkillSettings::default());

    // Save with whitespace, a duplicate, and an empty entry: the engine
    // normalizes instead of storing them verbatim.
    let RpcReply::Value(value) = engine
        .handle(
            methods::SAVE_SKILL_SETTINGS,
            serde_json::json!({
                "manualOnlySkills": ["  tdd  ", "grill-me", "tdd", ""],
                "disabledSkills": [" coach ", "archify", "coach", ""],
            }),
        )
        .await
        .unwrap()
    else {
        panic!("SaveSkillSettings did not return a value");
    };
    let state: SkillSettingsState = serde_json::from_value(value).unwrap();
    assert_eq!(
        state.settings.manual_only_skills,
        vec!["grill-me".to_string(), "tdd".to_string()]
    );
    assert_eq!(
        state.settings.disabled_skills,
        vec!["archify".to_string(), "coach".to_string()]
    );

    // The record is engine-owned (a fresh assemble on the same data dir —
    // a restart — reads the same settings back).
    drop(engine);
    let restarted = fixture.engine();
    let state = skill_settings_get(&restarted).await;
    assert_eq!(
        state.settings.manual_only_skills,
        vec!["grill-me".to_string(), "tdd".to_string()]
    );
    assert_eq!(
        state.settings.disabled_skills,
        vec!["archify".to_string(), "coach".to_string()]
    );
}

async fn skill_settings_get(engine: &LocalEngine) -> SkillSettingsState {
    let RpcReply::Value(value) = engine
        .handle(methods::GET_SKILL_SETTINGS, serde_json::json!({}))
        .await
        .unwrap()
    else {
        panic!("GetSkillSettings did not return a value");
    };
    serde_json::from_value(value).unwrap()
}
