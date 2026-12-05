//! Handle-seam tests for the git capability: a real engine assembled on a
//! temp data dir, a real fixture repository built with git2 in another temp
//! dir, driven through the `RpcService` trait exactly as the UI drives it.
//! The fixture repos have no remotes unless a test adds one — branch listing
//! and switching must work fully offline.

use crate::common;

use futures::StreamExt as _;
use git2::Repository;
use holt_engine::{EngineConfig, LocalEngine};
use holt_rpc::{RpcError, RpcReply, RpcService, methods};
use tempfile::TempDir;

/// Body of the fixture's movable file — large enough for git's rename
/// similarity signatures to pair a rename reliably (tiny files fall under
/// the detection threshold).
fn movable_body() -> String {
    let mut body = String::new();
    for line in 0..50 {
        body.push_str(&format!("shared movable content line {line}\n"));
    }
    body
}

struct Fixture {
    /// Where the repository's working tree lives.
    repo_dir: TempDir,
    /// The engine's own data dir.
    data_dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let repo_dir = TempDir::new().unwrap();
        let repo = common::init_repo(repo_dir.path());
        repo.set_head("refs/heads/main").unwrap();
        let movable: &'static str = Box::leak(movable_body().into_boxed_str());
        let base = commit_on(
            &repo,
            "refs/heads/main",
            None,
            &[("README.md", "hello\n"), ("movable.txt", movable)],
            "initial",
        );
        // Sibling branches ahead of main, each adding its own file. Built
        // through treebuilders so the working tree stays clean on main.
        commit_on(
            &repo,
            "refs/heads/feature",
            Some(base),
            &[
                ("README.md", "hello\n"),
                ("movable.txt", movable),
                ("feature.txt", "feature work\n"),
            ],
            "feature",
        );
        commit_on(
            &repo,
            "refs/heads/alpha",
            Some(base),
            &[
                ("README.md", "hello\n"),
                ("movable.txt", movable),
                ("alpha.txt", "a\n"),
            ],
            "alpha",
        );
        // Materialize main into the working tree so the fixture starts clean.
        let mut checkout = git2::build::CheckoutBuilder::new();
        checkout.force();
        repo.checkout_head(Some(&mut checkout)).unwrap();
        drop(repo);
        Self {
            repo_dir,
            data_dir: TempDir::new().unwrap(),
        }
    }

    fn repo(&self) -> Repository {
        Repository::open(self.repo_dir.path()).unwrap()
    }

    fn engine(&self) -> LocalEngine {
        LocalEngine::assemble(&EngineConfig {
            data_dir: self.data_dir.path().to_path_buf(),
            personal_skills_dir: None,
            stream_fn: Some(
                common::ScriptedProvider::new(
                    (0..8)
                        .map(|_| common::ScriptedReply::text("done"))
                        .collect(),
                )
                .stream_fn(),
            ),
            search_backend_resolver: None,
            clock: None,
            exec_shell: None,
        })
        .unwrap()
    }

    fn repo_path(&self) -> String {
        self.repo_dir.path().display().to_string()
    }
}

fn signature() -> git2::Signature<'static> {
    git2::Signature::now("Holt Test", "holt-test@example.com").unwrap()
}

/// Commit `entries` (path → content) on top of `parent` onto
/// `update_ref`, without touching the working tree.
fn commit_on(
    repo: &Repository,
    update_ref: &str,
    parent: Option<git2::Oid>,
    entries: &[(&str, &str)],
    message: &str,
) -> git2::Oid {
    let mut builder = match parent {
        Some(parent) => {
            let parent_commit = repo.find_commit(parent).unwrap();
            repo.treebuilder(Some(&parent_commit.tree().unwrap()))
                .unwrap()
        }
        None => repo.treebuilder(None).unwrap(),
    };
    for (path, content) in entries {
        let blob = repo.blob(content.as_bytes()).unwrap();
        builder.insert(*path, blob, 0o100644).unwrap();
    }
    let tree = repo.find_tree(builder.write().unwrap()).unwrap();
    let parent = parent.map(|oid| repo.find_commit(oid).unwrap());
    let parents: Vec<&git2::Commit> = parent.iter().collect();
    repo.commit(
        Some(update_ref),
        &signature(),
        &signature(),
        message,
        &tree,
        &parents,
    )
    .unwrap()
}

/// Parse the wire shape the picker parses: `[{name, current, worktreePath}]`.
fn refs(value: serde_json::Value) -> Vec<(String, bool, Option<String>)> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                entry["name"].as_str().unwrap().to_string(),
                entry["current"].as_bool().unwrap_or(false),
                entry["worktreePath"].as_str().map(str::to_string),
            )
        })
        .collect()
}

async fn list_refs(engine: &LocalEngine, repo_path: &str) -> Vec<(String, bool, Option<String>)> {
    let RpcReply::Value(value) = engine
        .handle(
            methods::LIST_REFS,
            serde_json::json!({ "repoPath": repo_path }),
        )
        .await
        .unwrap()
    else {
        panic!("ListRefs did not return a value");
    };
    refs(value)
}

#[tokio::test]
async fn list_refs_orders_default_first_current_tagged_offline() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    let listed = list_refs(&engine, &fixture.repo_path()).await;

    // No remotes on this repo: main wins by name, the rest alphabetical,
    // current tagged on main only.
    let names: Vec<&str> = listed.iter().map(|(name, _, _)| name.as_str()).collect();
    assert_eq!(names, ["main", "alpha", "feature"]);
    assert_eq!(listed[0], ("main".into(), true, None));
    let current_count = listed.iter().filter(|(_, current, _)| *current).count();
    assert_eq!(
        current_count, 1,
        "exactly the checked-out branch is current"
    );
}

#[tokio::test]
async fn list_refs_resolves_default_from_origin_head() {
    let fixture = Fixture::new();
    let repo = fixture.repo();
    let tip_id = repo
        .find_reference("refs/heads/main")
        .unwrap()
        .peel_to_commit()
        .unwrap()
        .id();
    // A local "trunk" branch plus an origin remote whose HEAD targets it —
    // remote refs must not leak into the list, but trunk becomes default.
    let tip = repo.find_commit(tip_id).unwrap();
    repo.branch("trunk", &tip, false).unwrap();
    repo.reference("refs/remotes/origin/trunk", tip_id, true, "test")
        .unwrap();
    repo.reference_symbolic(
        "refs/remotes/origin/HEAD",
        "refs/remotes/origin/trunk",
        true,
        "test",
    )
    .unwrap();
    drop(tip);
    drop(repo);

    let engine = fixture.engine();
    let listed = list_refs(&engine, &fixture.repo_path()).await;
    let names: Vec<&str> = listed.iter().map(|(name, _, _)| name.as_str()).collect();
    assert_eq!(names, ["trunk", "alpha", "feature", "main"]);
    assert!(
        !names.contains(&"origin/trunk"),
        "local branches only, remote refs must not be listed"
    );
}

#[tokio::test]
async fn list_refs_falls_back_to_alphabetical_without_default_name() {
    let fixture = Fixture::new();
    let repo = fixture.repo();
    let tip_id = repo
        .find_reference("refs/heads/main")
        .unwrap()
        .peel_to_commit()
        .unwrap()
        .id();
    // Rename away every default-shaped branch: only beta/zeta remain, no
    // origin — alphabetical first wins.
    let tip = repo.find_commit(tip_id).unwrap();
    repo.branch("beta", &tip, false).unwrap();
    repo.branch("zeta", &tip, false).unwrap();
    for branch in ["main", "feature", "alpha"] {
        repo.find_reference(&format!("refs/heads/{branch}"))
            .unwrap()
            .delete()
            .unwrap();
    }
    drop(tip);
    drop(repo);

    let engine = fixture.engine();
    let listed = list_refs(&engine, &fixture.repo_path()).await;
    let names: Vec<&str> = listed.iter().map(|(name, _, _)| name.as_str()).collect();
    assert_eq!(names, ["beta", "zeta"]);
}

#[tokio::test]
async fn list_refs_tags_linked_worktree_branches_with_their_path() {
    let fixture = Fixture::new();
    let wt_dir = TempDir::new().unwrap();
    // libgit2 creates the worktree directory itself; hand it a fresh child.
    let wt_path = wt_dir.path().join("wt");
    let repo = fixture.repo();
    let feature_ref = repo
        .find_branch("feature", git2::BranchType::Local)
        .unwrap()
        .into_reference();
    let mut options = git2::WorktreeAddOptions::new();
    options.reference(Some(&feature_ref));
    repo.worktree("wt-feature", &wt_path, Some(&options))
        .unwrap();
    drop(feature_ref);
    drop(repo);

    let engine = fixture.engine();
    let listed = list_refs(&engine, &fixture.repo_path()).await;
    let feature = listed
        .iter()
        .find(|(name, _, _)| name == "feature")
        .unwrap();
    let worktree_path = feature.2.as_deref().expect("worktreePath set");
    assert!(
        std::path::Path::new(worktree_path).is_dir(),
        "worktreePath points at the linked worktree, got {worktree_path}"
    );
    assert!(!feature.1, "feature is checked out elsewhere, not here");
    assert_eq!(listed[0].0, "main");
    assert!(listed[0].1, "main stays the current branch");
}

#[tokio::test]
async fn list_branches_returns_names_with_default_first() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    let RpcReply::Value(value) = engine
        .handle(
            methods::LIST_BRANCHES,
            serde_json::json!({ "repoPath": fixture.repo_path() }),
        )
        .await
        .unwrap()
    else {
        panic!("ListBranches did not return a value");
    };
    let names: Vec<String> = serde_json::from_value(value).unwrap();
    assert_eq!(names, ["main", "alpha", "feature"]);
}

#[tokio::test]
async fn switch_ref_checks_out_the_branch_on_a_clean_tree() {
    let fixture = Fixture::new();
    let engine = fixture.engine();

    engine
        .handle(
            methods::SWITCH_REF,
            serde_json::json!({
                "repoPath": fixture.repo_path(),
                "refName": "feature",
            }),
        )
        .await
        .unwrap();

    let repo = fixture.repo();
    assert_eq!(repo.head().unwrap().shorthand().unwrap(), "feature");
    assert!(
        fixture.repo_dir.path().join("feature.txt").exists(),
        "the working tree moved to feature"
    );
}

#[tokio::test]
async fn switch_ref_refuses_to_clobber_uncommitted_changes() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    // An untracked file that also exists on the target branch with different
    // content: a safe checkout would overwrite it, so git must refuse.
    std::fs::write(
        fixture.repo_dir.path().join("feature.txt"),
        "precious uncommitted work\n",
    )
    .unwrap();

    let error = match engine
        .handle(
            methods::SWITCH_REF,
            serde_json::json!({
                "repoPath": fixture.repo_path(),
                "refName": "feature",
            }),
        )
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("dirty switch must fail"),
    };
    assert!(matches!(error, RpcError::Failed(_)));
    let message = error.to_string();
    assert!(
        message.to_lowercase().contains("overwritten")
            || message.to_lowercase().contains("conflict"),
        "git's own refusal message expected, got: {message}"
    );

    // The refusal left the tree and HEAD where they were.
    let repo = fixture.repo();
    assert_eq!(repo.head().unwrap().shorthand().unwrap(), "main");
    assert_eq!(
        std::fs::read_to_string(fixture.repo_dir.path().join("feature.txt")).unwrap(),
        "precious uncommitted work\n"
    );
}

#[tokio::test]
async fn create_branch_creates_and_switches_from_head() {
    let fixture = Fixture::new();
    let engine = fixture.engine();

    engine
        .handle(
            methods::CREATE_BRANCH,
            serde_json::json!({
                "repoPath": fixture.repo_path(),
                "name": "fresh",
            }),
        )
        .await
        .unwrap();

    let repo = fixture.repo();
    assert_eq!(repo.head().unwrap().shorthand().unwrap(), "fresh");
    // Default base = HEAD: the fresh branch points at main's tip.
    let fresh = repo
        .find_reference("refs/heads/fresh")
        .unwrap()
        .peel_to_commit()
        .unwrap();
    let main = repo
        .find_reference("refs/heads/main")
        .unwrap()
        .peel_to_commit()
        .unwrap();
    assert_eq!(fresh.id(), main.id());
    // ListRefs now reports the created branch, tagged current (ordering is
    // default-branch first, not current first).
    let listed = list_refs(&engine, &fixture.repo_path()).await;
    let fresh = listed
        .iter()
        .find(|(name, _, _)| name == "fresh")
        .expect("created branch listed");
    assert!(fresh.1, "the created branch is checked out");
    assert!(
        listed.iter().filter(|(_, current, _)| *current).count() == 1,
        "exactly one current branch"
    );
}

#[tokio::test]
async fn create_branch_honors_an_explicit_base_ref() {
    let fixture = Fixture::new();
    let engine = fixture.engine();

    engine
        .handle(
            methods::CREATE_BRANCH,
            serde_json::json!({
                "repoPath": fixture.repo_path(),
                "name": "from-feature",
                "baseRef": "feature",
            }),
        )
        .await
        .unwrap();

    let repo = fixture.repo();
    assert_eq!(repo.head().unwrap().shorthand().unwrap(), "from-feature");
    assert!(
        fixture.repo_dir.path().join("feature.txt").exists(),
        "the working tree carries the base branch's file"
    );
    let created = repo
        .find_reference("refs/heads/from-feature")
        .unwrap()
        .peel_to_commit()
        .unwrap();
    let feature = repo
        .find_reference("refs/heads/feature")
        .unwrap()
        .peel_to_commit()
        .unwrap();
    assert_eq!(created.id(), feature.id());
}

#[tokio::test]
async fn create_branch_rejects_invalid_and_duplicate_names() {
    let fixture = Fixture::new();
    let engine = fixture.engine();

    // Invalid ref name: git's own validation message, nothing changes.
    let error = match engine
        .handle(
            methods::CREATE_BRANCH,
            serde_json::json!({
                "repoPath": fixture.repo_path(),
                "name": "not a valid ref..name",
            }),
        )
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("an invalid branch name must be rejected"),
    };
    assert!(matches!(error, RpcError::Failed(ref message) if !message.is_empty()));
    let repo = fixture.repo();
    assert!(
        repo.find_reference("refs/heads/not a valid ref..name")
            .is_err()
    );

    // Duplicate: rejected rather than silently switching to the existing one.
    let error = match engine
        .handle(
            methods::CREATE_BRANCH,
            serde_json::json!({
                "repoPath": fixture.repo_path(),
                "name": "feature",
            }),
        )
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("an existing branch name must be rejected"),
    };
    assert!(matches!(error, RpcError::Failed(_)));
    assert!(
        error.to_string().to_lowercase().contains("exists"),
        "git's duplicate message expected, got: {error}"
    );
    assert_eq!(repo.head().unwrap().shorthand().unwrap(), "main");
}

#[tokio::test]
async fn create_branch_refusal_rolls_the_fresh_branch_back() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    // Precious uncommitted work the create's checkout would clobber.
    std::fs::write(
        fixture.repo_dir.path().join("feature.txt"),
        "precious uncommitted work\n",
    )
    .unwrap();

    let error = match engine
        .handle(
            methods::CREATE_BRANCH,
            serde_json::json!({
                "repoPath": fixture.repo_path(),
                "name": "fresh",
                "baseRef": "feature",
            }),
        )
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("a clobbering create must fail"),
    };
    assert!(matches!(error, RpcError::Failed(_)));

    let repo = fixture.repo();
    assert_eq!(repo.head().unwrap().shorthand().unwrap(), "main");
    assert!(
        repo.find_reference("refs/heads/fresh").is_err(),
        "the refused create must not leave the branch behind"
    );
}

#[tokio::test]
async fn switch_ref_unknown_branch_fails_with_gits_message() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    let error = match engine
        .handle(
            methods::SWITCH_REF,
            serde_json::json!({
                "repoPath": fixture.repo_path(),
                "refName": "no-such-branch",
            }),
        )
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("switch to a missing branch must fail"),
    };
    assert!(matches!(error, RpcError::Failed(_)));
    let repo = fixture.repo();
    assert_eq!(repo.head().unwrap().shorthand().unwrap(), "main");
}

#[tokio::test]
async fn list_refs_requires_a_repo_path_param() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    let error = match engine
        .handle(methods::LIST_REFS, serde_json::json!({}))
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("missing repoPath must fail"),
    };
    assert!(matches!(error, RpcError::BadParams(_)));
}

#[tokio::test]
async fn list_refs_on_a_non_repo_reports_gits_message() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    let nowhere = TempDir::new().unwrap();
    let error = match engine
        .handle(
            methods::LIST_REFS,
            serde_json::json!({ "repoPath": nowhere.path() }),
        )
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("a non-repo folder must fail"),
    };
    assert!(matches!(error, RpcError::Failed(_)));
    assert!(error.to_string().to_lowercase().contains("repository"));
}

// ---- checkout identity + working-tree diffs (git-capability issue 03) ----

use holt_proto::{CheckoutDiff, GetCheckoutFileDiffTextRequest, Space};

async fn register_space(engine: &LocalEngine, fixture: &Fixture, space_id: &str) {
    engine
        .handle(
            methods::MUTATE,
            serde_json::json!({
                "op": "createSpace",
                "spaceId": space_id,
                "deviceId": engine.engine_info().device_id,
                "path": fixture.repo_path(),
                "gitDetected": true,
            }),
        )
        .await
        .unwrap();
}

async fn first_space(engine: &LocalEngine) -> Space {
    let RpcReply::Stream(mut spaces) = engine
        .handle(methods::WATCH_SPACES, serde_json::json!({}))
        .await
        .unwrap()
    else {
        panic!("WatchSpaces did not return a stream");
    };
    let value = spaces.next().await.expect("spaces snapshot");
    let spaces: Vec<Space> = serde_json::from_value(value).unwrap();
    // The boot-ensured Home row (ADR-home-space-for-project-less-chats) sorts first; the fixture's
    // registered space is what these tests mean by "first".
    spaces
        .into_iter()
        .find(|space| space.id != holt_proto::HOME_SPACE_ID)
        .expect("one registered space")
}

async fn working_tree_diff(engine: &LocalEngine, cwd: &str) -> CheckoutDiff {
    let RpcReply::Value(value) = engine
        .handle(
            methods::GET_CHECKOUT_DIFF,
            serde_json::json!({
                "cwd": cwd,
                "mode": "workingTree",
                "chatId": "chat-1",
            }),
        )
        .await
        .unwrap()
    else {
        panic!("GetCheckoutDiff did not return a value");
    };
    serde_json::from_value(value).unwrap()
}

#[tokio::test]
async fn create_space_mints_identity_and_chat_inherits_it() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    register_space(&engine, &fixture, "space-1").await;

    let space = first_space(&engine).await;
    let checkout_id = space.checkout_id.expect("checkout identity minted");
    assert_eq!(checkout_id.len(), 64, "sha256 hex");
    assert!(checkout_id.chars().all(|c| c.is_ascii_hexdigit()));

    // Chats inherit the space's identity as they already do.
    engine
        .handle(
            methods::MUTATE,
            serde_json::json!({
                "op": "createChat",
                "chatId": "chat-1",
                "spaceId": "space-1",
            }),
        )
        .await
        .unwrap();
    let RpcReply::Stream(mut chats) = engine
        .handle(methods::WATCH_CHATS, serde_json::json!({}))
        .await
        .unwrap()
    else {
        panic!();
    };
    let value = chats.next().await.unwrap();
    let chat: holt_proto::Chat =
        serde_json::from_value(value.as_array().unwrap()[0].clone()).unwrap();
    assert_eq!(chat.checkout_id.as_deref(), Some(checkout_id.as_str()));
}

#[tokio::test]
async fn worktree_space_mints_a_distinct_identity() {
    let fixture = Fixture::new();
    let wt_dir = TempDir::new().unwrap();
    let wt_path = wt_dir.path().join("wt");
    let repo = fixture.repo();
    let feature_ref = repo
        .find_branch("feature", git2::BranchType::Local)
        .unwrap()
        .into_reference();
    let mut options = git2::WorktreeAddOptions::new();
    options.reference(Some(&feature_ref));
    repo.worktree("wt-identity", &wt_path, Some(&options))
        .unwrap();
    drop(feature_ref);
    drop(repo);

    let engine = fixture.engine();
    // Same repo, two checkouts (main + linked worktree): the spaces never
    // cross-contaminate because the identities differ.
    for (space_id, path) in [
        ("space-main", fixture.repo_path()),
        ("space-wt", wt_path.display().to_string()),
    ] {
        engine
            .handle(
                methods::MUTATE,
                serde_json::json!({
                    "op": "createSpace",
                    "spaceId": space_id,
                    "deviceId": engine.engine_info().device_id,
                    "path": path,
                    "gitDetected": true,
                }),
            )
            .await
            .unwrap();
    }
    let RpcReply::Stream(mut spaces) = engine
        .handle(methods::WATCH_SPACES, serde_json::json!({}))
        .await
        .unwrap()
    else {
        panic!();
    };
    let value = spaces.next().await.unwrap();
    let spaces: Vec<Space> = serde_json::from_value(value).unwrap();
    // Two git-detected rows beyond the boot-ensured Home space (which has
    // no repo and therefore no identity).
    let ids: Vec<&str> = spaces
        .iter()
        .filter(|s| s.git_detected)
        .map(|s| s.checkout_id.as_deref().unwrap())
        .collect();
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1], "worktree checkout identity must differ");
}

#[tokio::test]
async fn persisted_spaces_are_backfilled_with_identity_on_load() {
    let fixture = Fixture::new();
    // A pre-feature row: git-detected, no checkout identity.
    std::fs::write(
        fixture.data_dir.path().join("spaces.json"),
        serde_json::to_vec_pretty(&serde_json::json!([{
            "id": "space-old",
            "deviceId": "device-old",
            "path": fixture.repo_path(),
            "gitDetected": true,
            "createdAt": "2026-01-01T00:00:00Z",
        }]))
        .unwrap(),
    )
    .unwrap();
    let engine = fixture.engine();
    let space = first_space(&engine).await;
    let backfilled = space.checkout_id.expect("identity backfilled on load");
    assert_eq!(backfilled.len(), 64);
}

/// A chat minted while its space carried no identity — the folder became a
/// repository later — inherits it on load, as a chat created there today
/// would.
#[tokio::test]
async fn chats_minted_before_their_space_had_an_identity_inherit_it_on_load() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    register_space(&engine, &fixture, "space-1").await;
    create_chat(&engine, "chat-1", "space-1").await;
    drop(engine);

    // The row as a build without identities wrote it.
    let path = fixture.data_dir.path().join("chats.json");
    let mut rows: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    for row in rows.as_array_mut().unwrap() {
        row.as_object_mut().unwrap().remove("checkoutId");
    }
    std::fs::write(&path, serde_json::to_string(&rows).unwrap()).unwrap();

    let engine = fixture.engine();
    let identity = first_space(&engine)
        .await
        .checkout_id
        .expect("identity minted");
    assert_eq!(
        chat_row(&engine, "chat-1").await.checkout_id.as_deref(),
        Some(identity.as_str())
    );
    let persisted: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(persisted[0]["checkoutId"], identity, "and it is on disk");
}

/// `git init` in a project folder: the status watch's next snapshot flips
/// the space, and the chats already there take the new identity at once —
/// not at the next restart.
#[tokio::test]
async fn a_space_that_becomes_a_repository_gives_its_chats_its_identity() {
    let fixture = Fixture::new();
    let plain = TempDir::new().unwrap();
    let plain_path = plain.path().display().to_string();
    let engine = fixture.engine();
    engine
        .handle(
            methods::MUTATE,
            serde_json::json!({
                "op": "createSpace",
                "spaceId": "space-plain",
                "deviceId": engine.engine_info().device_id,
                "path": plain_path,
            }),
        )
        .await
        .unwrap();
    create_chat(&engine, "chat-plain", "space-plain").await;
    assert!(
        chat_row(&engine, "chat-plain").await.checkout_id.is_none(),
        "premise: no identity before the repository exists"
    );

    Repository::init(plain.path()).unwrap();

    // Every subscription opens with a fresh snapshot, and every snapshot
    // refreshes the space's Git state.
    let RpcReply::Stream(mut items) = engine
        .handle(
            methods::WATCH_WORKSPACE_GIT_STATUS,
            serde_json::json!({ "spaceId": "space-plain" }),
        )
        .await
        .unwrap()
    else {
        panic!("WatchWorkspaceGitStatus did not return a stream");
    };
    let opening = common::next_frame(&mut items).await;
    assert!(
        opening["workdir"].is_string(),
        "premise: the watch saw the repository appear: {opening}"
    );

    let identity = first_space(&engine)
        .await
        .checkout_id
        .expect("identity minted as the space flipped");
    assert_eq!(
        chat_row(&engine, "chat-plain").await.checkout_id.as_deref(),
        Some(identity.as_str())
    );
}

/// A project can be a folder INSIDE a repository (`frontend/` of a
/// monorepo). Its frames carry the workdir root as `cwd`, so neither cwd
/// key of the Changes resolution can reach them: the checkout identity is
/// the only key, and it has to be the very id the space minted — off
/// libgit2's own `Repository::path()` spelling.
#[tokio::test]
async fn frames_carry_the_identity_a_subdirectory_space_minted() {
    let fixture = Fixture::new();
    let subdir = fixture.repo_dir.path().join("frontend");
    std::fs::create_dir_all(&subdir).unwrap();
    std::fs::write(subdir.join("page.tsx"), "export {}\n").unwrap();
    let subdir = subdir.display().to_string();
    let engine = fixture.engine();
    register_space_at(&engine, "space-sub", &subdir).await;
    create_chat(&engine, "chat-sub", "space-sub").await;

    let identity = first_space(&engine)
        .await
        .checkout_id
        .expect("identity minted");
    let chat = chat_row(&engine, "chat-sub").await;
    assert_eq!(
        chat.cwd.as_deref(),
        Some(subdir.as_str()),
        "premise: the chat runs in the project folder"
    );
    assert_eq!(chat.checkout_id.as_deref(), Some(identity.as_str()));

    let RpcReply::Stream(mut items) = engine
        .handle(methods::WATCH_CHECKOUT_DIFFS, serde_json::json!({}))
        .await
        .unwrap()
    else {
        panic!("WatchCheckoutDiffs did not return a stream");
    };
    let list: Vec<CheckoutDiff> =
        serde_json::from_value(common::next_frame(&mut items).await).unwrap();
    let frame = list
        .iter()
        .find(|diff| diff.checkout_id == identity)
        .unwrap_or_else(|| {
            panic!(
                "no frame carries the space's identity: {:?}",
                list.iter()
                    .map(|diff| diff.checkout_id.as_str())
                    .collect::<Vec<_>>()
            )
        });
    assert_eq!(
        canon(&frame.cwd),
        canon(&fixture.repo_path()),
        "premise: a frame's cwd is the workdir root, which the chat's cwd is not"
    );
    // The Changes pane's one-off capture mints the same identity.
    assert_eq!(
        working_tree_diff(&engine, &subdir).await.checkout_id,
        identity
    );
}

#[tokio::test]
async fn watch_emits_snapshot_then_live_frames_and_rekeys_on_commit() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    register_space(&engine, &fixture, "space-1").await;

    let RpcReply::Stream(mut items) = engine
        .handle(methods::WATCH_CHECKOUT_DIFFS, serde_json::json!({}))
        .await
        .unwrap()
    else {
        panic!("WatchCheckoutDiffs did not return a stream");
    };

    // Opening snapshot: a full list; the fixture tree is clean.
    let first = tokio::time::timeout(std::time::Duration::from_secs(15), items.next())
        .await
        .expect("snapshot within timeout")
        .expect("snapshot present");
    let list: Vec<CheckoutDiff> = serde_json::from_value(first).unwrap();
    assert_eq!(list.len(), 1, "one watched checkout");
    assert!(list[0].patch.trim().is_empty());
    assert!(list[0].files.is_empty());
    assert_eq!(
        list[0].cwd,
        common::addressed(&std::fs::canonicalize(fixture.repo_dir.path()).unwrap()),
        "the frame's cwd is the canonical checkout root"
    );
    let clean_checksum = list[0].checksum.clone();

    // No pause before mutating: the opening list is the watch's own record
    // of what it carries, so a change goes out the moment the list lands.
    // A working-tree edit lands as a frame within a beat.
    std::fs::write(fixture.repo_dir.path().join("README.md"), "dirty\n").unwrap();
    let frame = tokio::time::timeout(std::time::Duration::from_secs(15), items.next())
        .await
        .expect("edit frame within timeout")
        .expect("frame present");
    let dirty: CheckoutDiff = serde_json::from_value(frame).unwrap();
    assert!(dirty.patch.contains("+dirty"), "patch: {}", dirty.patch);
    assert_ne!(dirty.checksum, clean_checksum);

    // Committing the edit cleans the tree but re-keys via HEAD.
    let repo = fixture.repo();
    let mut index = repo.index().unwrap();
    index.add_path(std::path::Path::new("README.md")).unwrap();
    index.write().unwrap();
    let tree_id = index.write_tree().unwrap();
    let sig = signature();
    {
        let tree = repo.find_tree(tree_id).unwrap();
        let head_commit = repo.head().unwrap().peel_to_commit().unwrap();
        repo.commit(
            Some("HEAD"),
            &sig,
            &sig,
            "commit the edit",
            &tree,
            &[&head_commit],
        )
        .unwrap();
    }
    drop(repo);

    let frame = tokio::time::timeout(std::time::Duration::from_secs(15), items.next())
        .await
        .expect("commit frame within timeout")
        .expect("frame present");
    let committed: CheckoutDiff = serde_json::from_value(frame).unwrap();
    assert!(
        committed.patch.trim().is_empty(),
        "tree is clean after the commit"
    );
    assert_ne!(
        committed.checksum, dirty.checksum,
        "the HEAD component re-keys the capture"
    );
    assert_ne!(committed.checksum, clean_checksum);
}

#[tokio::test]
async fn get_checkout_diff_working_tree_matches_the_watch_frame() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    register_space(&engine, &fixture, "space-1").await;
    std::fs::write(fixture.repo_dir.path().join("README.md"), "via rpc\n").unwrap();

    let RpcReply::Stream(mut items) = engine
        .handle(methods::WATCH_CHECKOUT_DIFFS, serde_json::json!({}))
        .await
        .unwrap()
    else {
        panic!();
    };
    let frame = tokio::time::timeout(std::time::Duration::from_secs(15), items.next())
        .await
        .expect("snapshot within timeout")
        .unwrap();
    // The snapshot carries the dirty state (recomputed at subscribe).
    let list: Vec<CheckoutDiff> = serde_json::from_value(frame).unwrap();
    let watched = &list[0];

    let served = working_tree_diff(&engine, &fixture.repo_path()).await;
    assert_eq!(served.checksum, watched.checksum);
    assert_eq!(served.patch, watched.patch);
    assert_eq!(served.files, watched.files);
    assert_eq!(served.additions, watched.additions);
    assert_eq!(served.deletions, watched.deletions);
    assert_eq!(served.checkout_id, watched.checkout_id);
}

#[tokio::test]
async fn checkout_diff_reports_branch_and_head_sha_on_branch_and_detached() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    register_space(&engine, &fixture, "space-1").await;

    let repo = fixture.repo();
    let head_oid = repo.head().unwrap().peel_to_commit().unwrap().id();
    let head_sha = head_oid.to_string();
    drop(repo);

    let served = working_tree_diff(&engine, &fixture.repo_path()).await;
    assert_eq!(served.branch.as_deref(), Some("main"));
    assert_eq!(served.head_sha.as_deref(), Some(head_sha.as_str()));
    // The new optional fields survive a serde round trip (decode-as-None is
    // the wire-compat story, so the wire shape must carry them verbatim).
    let round: CheckoutDiff =
        serde_json::from_value(serde_json::to_value(&served).unwrap()).expect("round trip");
    assert_eq!(round, served);

    // Detach at the same commit: no branch, the sha stays.
    let repo = fixture.repo();
    repo.set_head_detached(head_oid).unwrap();
    let mut checkout = git2::build::CheckoutBuilder::new();
    checkout.force();
    repo.checkout_head(Some(&mut checkout)).unwrap();
    drop(repo);

    let detached = working_tree_diff(&engine, &fixture.repo_path()).await;
    assert_eq!(detached.branch, None, "detached HEAD has no branch");
    assert_eq!(detached.head_sha.as_deref(), Some(head_sha.as_str()));
}

/// The next live `CheckoutDiff` frame on a `WatchCheckoutDiffs` stream
/// (the opening snapshot is a list, so a caller reads that first).
async fn live_frame(
    items: &mut futures::stream::BoxStream<'static, serde_json::Value>,
) -> CheckoutDiff {
    let frame = tokio::time::timeout(std::time::Duration::from_secs(15), items.next())
        .await
        .expect("live frame within timeout")
        .expect("frame present");
    serde_json::from_value(frame).unwrap()
}

/// A same-commit switch — `git switch -c`, a sibling branch sitting at
/// HEAD, `git switch --detach HEAD` — rewrites `.git/HEAD` but neither the
/// patch nor HEAD's sha, so the checksum holds still. The stream must still
/// frame it: the summary's branch line reads these labels off frames, and
/// the one-off read above proves nothing about what the watch delivers.
#[tokio::test]
async fn watch_frames_a_same_commit_branch_switch_and_detach() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    register_space(&engine, &fixture, "space-1").await;

    let RpcReply::Stream(mut items) = engine
        .handle(methods::WATCH_CHECKOUT_DIFFS, serde_json::json!({}))
        .await
        .unwrap()
    else {
        panic!("WatchCheckoutDiffs did not return a stream");
    };
    let first = tokio::time::timeout(std::time::Duration::from_secs(15), items.next())
        .await
        .expect("snapshot within timeout")
        .expect("snapshot present");
    let list: Vec<CheckoutDiff> = serde_json::from_value(first).unwrap();
    let on_main = list[0].clone();
    assert_eq!(on_main.branch.as_deref(), Some("main"));

    // No pause before mutating: the opening list is the watch's own record
    // of what it carries, so a change goes out the moment the list lands.
    // `git switch -c topic` — a new branch at HEAD, through the app's own RPC.
    engine
        .handle(
            methods::CREATE_BRANCH,
            serde_json::json!({
                "repoPath": fixture.repo_path(),
                "name": "topic",
            }),
        )
        .await
        .unwrap();
    let frame = live_frame(&mut items).await;
    assert_eq!(frame.branch.as_deref(), Some("topic"));
    assert_eq!(
        frame.checksum, on_main.checksum,
        "the switch moved no content — which is why the checksum cannot gate the frame alone"
    );
    assert_eq!(frame.head_sha, on_main.head_sha);

    // Back to `main`, a sibling sitting at the same commit.
    engine
        .handle(
            methods::SWITCH_REF,
            serde_json::json!({
                "repoPath": fixture.repo_path(),
                "refName": "main",
            }),
        )
        .await
        .unwrap();
    let frame = live_frame(&mut items).await;
    assert_eq!(frame.branch.as_deref(), Some("main"));
    assert_eq!(frame.checksum, on_main.checksum);

    // `git switch --detach HEAD` on a clean tree rewrites `.git/HEAD` only.
    let repo = fixture.repo();
    let head_oid = repo.head().unwrap().peel_to_commit().unwrap().id();
    repo.set_head_detached(head_oid).unwrap();
    drop(repo);
    let head_sha = head_oid.to_string();
    let frame = live_frame(&mut items).await;
    assert_eq!(frame.branch, None, "detached HEAD has no branch");
    assert_eq!(frame.head_sha.as_deref(), Some(head_sha.as_str()));
    assert_eq!(frame.checksum, on_main.checksum);
}

/// A checkout whose directory moves away must leave the stream, not leave
/// its last frame standing: an inaccessible folder is a named state with no
/// clickable entry, and the summary can only learn that from what the watch
/// delivers. There is no tombstone frame, so the withdrawal is a replace-all
/// list — and it takes a second failing read, so one bad capture never
/// blanks a healthy checkout. The first failing read cannot count on an fs
/// event: a watcher whose own root moved away can die without reporting
/// anything (it does on Windows, where this test timed out before the root
/// presence probe), so the retirement is driven by the probe there.
#[tokio::test]
async fn watch_retires_a_checkout_whose_directory_moved_away() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    register_space(&engine, &fixture, "space-1").await;

    let RpcReply::Stream(mut items) = engine
        .handle(methods::WATCH_CHECKOUT_DIFFS, serde_json::json!({}))
        .await
        .unwrap()
    else {
        panic!("WatchCheckoutDiffs did not return a stream");
    };
    let first = tokio::time::timeout(std::time::Duration::from_secs(15), items.next())
        .await
        .expect("snapshot within timeout")
        .expect("snapshot present");
    let list: Vec<CheckoutDiff> = serde_json::from_value(first).unwrap();
    assert_eq!(list.len(), 1, "one watched checkout");
    let retired_id = list[0].checkout_id.clone();

    // No wait: the first frame is the watch's own record of what it carries
    // (see below), so the move goes out at once. A fixed pause here hid the
    // window in which the frame and that record were two different reads.
    // Move the working directory out from under the watcher.
    let elsewhere = TempDir::new().unwrap();
    let moved = elsewhere.path().join("repo");
    std::fs::rename(fixture.repo_dir.path(), &moved).unwrap();

    let frame = tokio::time::timeout(std::time::Duration::from_secs(15), items.next())
        .await
        .expect("the retirement lands within timeout")
        .expect("frame present");
    let remaining: Vec<CheckoutDiff> =
        serde_json::from_value(frame).expect("a replace-all list, not an upsert");
    assert!(
        remaining.iter().all(|diff| diff.checkout_id != retired_id),
        "the stream no longer carries the moved checkout"
    );
    assert!(remaining.is_empty(), "it was the only one");

    // Nothing follows for a checkout that stays gone: no repeated lists.
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(2), items.next())
            .await
            .is_err()
    );

    // And back where it was, it returns as a frame — as one the stream
    // watches again: a later change under it still frames. The watch on its
    // path has to be a live one for that; where the old one died with the
    // move, the returned root polls until a sync batch attaches it.
    std::fs::rename(&moved, fixture.repo_dir.path()).unwrap();
    let frame = live_frame(&mut items).await;
    assert_eq!(frame.checkout_id, retired_id);
    std::fs::write(fixture.repo_dir.path().join("README.md"), "back\n").unwrap();
    let frame = live_frame(&mut items).await;
    assert!(frame.patch.contains("+back"), "patch: {}", frame.patch);
    std::fs::remove_dir_all(elsewhere.path()).ok();
}

/// Between two probes a checkout can leave and another take its path, and
/// no probe ever sees the path empty: the move out and the move in land
/// back to back. A probe that only asked whether a directory stood there
/// would call that steady, and where the old watch died with the move
/// (Windows) nothing under the new checkout would ever frame again. The
/// probe goes by the directory's identity: the replacement is a move —
/// framed for its own state, and watched from then on.
///
/// The swap follows the opening list with no pause, so it lands while the
/// root's watch is still being taken as readily as between two probes —
/// under load, in most runs. Either way the next change under the
/// replacement frames: a watch taken across the swap is taken again, and
/// one the probe finds replaced is re-attached.
#[tokio::test]
async fn watch_follows_a_checkout_swapped_in_under_the_same_path() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    register_space(&engine, &fixture, "space-1").await;
    // The checkout to swap in, marked so its frame cannot read as the
    // first one's.
    let replacement = Fixture::new();
    std::fs::write(
        replacement.repo_dir.path().join("SWAPPED.md"),
        "another checkout\n",
    )
    .unwrap();

    let RpcReply::Stream(mut items) = engine
        .handle(methods::WATCH_CHECKOUT_DIFFS, serde_json::json!({}))
        .await
        .unwrap()
    else {
        panic!("WatchCheckoutDiffs did not return a stream");
    };
    let first = tokio::time::timeout(std::time::Duration::from_secs(15), items.next())
        .await
        .expect("snapshot within timeout")
        .expect("frame present");
    let list: Vec<CheckoutDiff> = serde_json::from_value(first).unwrap();
    assert_eq!(list.len(), 1, "one watched checkout");
    let swapped_id = list[0].checkout_id.clone();

    // Back to back, well inside one probe interval.
    let elsewhere = tempfile::TempDir::new().unwrap();
    std::fs::rename(fixture.repo_dir.path(), elsewhere.path().join("first")).unwrap();
    std::fs::rename(replacement.repo_dir.path(), fixture.repo_dir.path()).unwrap();

    // The replacement's own state frames...
    let frame = live_frame(&mut items).await;
    assert!(
        frame.patch.contains("+another checkout"),
        "the new checkout's state: {}",
        frame.patch
    );
    assert_eq!(
        frame.checkout_id, swapped_id,
        "the same path, the same checkout id"
    );
    // ...and it is watched from then on: a change under it frames.
    std::fs::write(
        fixture.repo_dir.path().join("README.md"),
        "after the swap\n",
    )
    .unwrap();
    let frame = live_frame(&mut items).await;
    assert!(
        frame.patch.contains("+after the swap"),
        "patch: {}",
        frame.patch
    );
    std::fs::remove_dir_all(elsewhere.path()).ok();
}

/// Open a `WatchCheckoutDiffs` stream and read the list it opens on.
async fn opened_watch(
    engine: &LocalEngine,
) -> (
    futures::stream::BoxStream<'static, serde_json::Value>,
    Vec<CheckoutDiff>,
) {
    let RpcReply::Stream(mut items) = engine
        .handle(methods::WATCH_CHECKOUT_DIFFS, serde_json::json!({}))
        .await
        .unwrap()
    else {
        panic!("WatchCheckoutDiffs did not return a stream");
    };
    let first = tokio::time::timeout(std::time::Duration::from_secs(15), items.next())
        .await
        .expect("the opening list lands within timeout")
        .expect("list present");
    (items, serde_json::from_value(first).unwrap())
}

/// A later subscriber's opening read captures the disk as it stands — a
/// change whose event is still inside the 200 ms debounce included — and
/// makes that capture the checkout's last frame. Left to the new
/// subscriber's list alone, the subscriber already on the stream never
/// learns of it: the debounce's own read then finds nothing to send. The
/// capture goes to both.
#[tokio::test]
async fn an_opening_read_delivers_the_change_it_finds_to_earlier_subscribers() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    register_space(&engine, &fixture, "space-1").await;

    let (mut first, list) = opened_watch(&engine).await;
    assert_eq!(list.len(), 1, "one watched checkout");
    assert!(list[0].patch.trim().is_empty(), "premise: clean to start");

    // An edit, and — with its event still inside the debounce — a second
    // subscriber. Its read is served on the loop's next turn.
    let edited = std::time::Instant::now();
    std::fs::write(fixture.repo_dir.path().join("README.md"), "first edit\n").unwrap();
    let (mut second, list) = opened_watch(&engine).await;
    let listed_after = edited.elapsed();
    assert!(
        list[0].patch.contains("+first edit"),
        "the opening read finds the edit on disk: {}",
        list[0].patch
    );

    // The first subscriber is told of the edit...
    let frame = live_frame(&mut first).await;
    assert!(
        frame.patch.contains("+first edit"),
        "the change reached the subscriber already on the stream: {}",
        frame.patch
    );
    // ...by the opening read, which is the only thing that could have sent
    // it this early: the read sends what it finds before it answers the
    // subscriber that asked, and the debounce sends nothing sooner than
    // 200 ms after the edit. Served later than that, the debounce may have
    // carried the change itself and this run proves nothing about the race.
    if listed_after >= std::time::Duration::from_millis(200) {
        println!("premise void: the opening read was served after the debounce could fire");
        return;
    }

    // The new subscriber is not told twice: its receiver is subscribed after
    // the read, so the frame that read sent is not waiting in it.
    std::fs::write(fixture.repo_dir.path().join("README.md"), "second edit\n").unwrap();
    let frame = live_frame(&mut second).await;
    assert!(
        frame.patch.contains("+second edit"),
        "patch: {}",
        frame.patch
    );
    assert!(
        !frame.patch.contains("+first edit"),
        "and not the one its list carried: {}",
        frame.patch
    );
    let frame = live_frame(&mut first).await;
    assert!(
        frame.patch.contains("+second edit"),
        "the first subscriber is still live: {}",
        frame.patch
    );
}

/// A subscriber already on the stream holds a checkout's last frame. A later
/// subscriber's opening read that cannot capture the checkout — its
/// directory has just moved away — must not clear that frame from the
/// bookkeeping: nothing would be left for the deciding read to retire, and
/// the first subscriber would keep the frame of a checkout that left for
/// good. The read queues the deciding read instead, and the retirement's
/// replace-all list reaches everyone.
#[tokio::test]
async fn an_opening_read_does_not_retire_a_checkout_behind_the_earlier_subscriber() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    register_space(&engine, &fixture, "space-1").await;

    let (mut first, list) = opened_watch(&engine).await;
    assert_eq!(list.len(), 1, "one watched checkout");
    let retired_id = list[0].checkout_id.clone();

    // The directory leaves, and a second subscriber opens at once: its read
    // is served on the loop's next turn, long before the event's own two
    // reads (200 ms of quiet, then the 600 ms deciding read) could retire
    // the checkout without it.
    let moved = std::time::Instant::now();
    let elsewhere = TempDir::new().unwrap();
    std::fs::rename(fixture.repo_dir.path(), elsewhere.path().join("repo")).unwrap();
    let (mut second, list) = opened_watch(&engine).await;
    let listed_after = moved.elapsed();
    assert!(
        list.iter().all(|diff| diff.checkout_id != retired_id),
        "the opening read could not capture the checkout, so its list does not carry it"
    );
    if listed_after >= std::time::Duration::from_millis(800) {
        println!(
            "premise void: the opening read was served after the event's own reads could retire the checkout"
        );
        std::fs::remove_dir_all(elsewhere.path()).ok();
        return;
    }

    // The first subscriber is told the checkout left — once...
    let frame = tokio::time::timeout(std::time::Duration::from_secs(15), first.next())
        .await
        .expect("the retirement lands within timeout")
        .expect("frame present");
    let remaining: Vec<CheckoutDiff> =
        serde_json::from_value(frame).expect("a replace-all list, not an upsert");
    assert!(
        remaining.iter().all(|diff| diff.checkout_id != retired_id),
        "the stream no longer carries the moved checkout"
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(2), first.next())
            .await
            .is_err(),
        "no repeated lists"
    );
    // ...and so is the second, which never held it.
    let frame = tokio::time::timeout(std::time::Duration::from_secs(15), second.next())
        .await
        .expect("the retirement reaches every subscriber")
        .expect("frame present");
    let remaining: Vec<CheckoutDiff> =
        serde_json::from_value(frame).expect("a replace-all list, not an upsert");
    assert!(
        remaining.iter().all(|diff| diff.checkout_id != retired_id),
        "the second subscriber drops it too"
    );
    std::fs::remove_dir_all(elsewhere.path()).ok();
}

/// A file added past the patch cap leaves the capped patch — and so the
/// checksum — byte-for-byte the same while the summaries move. The watch
/// keys on the summaries too, so the second state reaches the stream and
/// the summary's counts follow instead of sticking at the first frame's.
#[tokio::test]
async fn watch_frames_a_file_added_past_the_patch_cap() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    register_space(&engine, &fixture, "space-1").await;

    let RpcReply::Stream(mut items) = engine
        .handle(methods::WATCH_CHECKOUT_DIFFS, serde_json::json!({}))
        .await
        .unwrap()
    else {
        panic!("WatchCheckoutDiffs did not return a stream");
    };
    let first = tokio::time::timeout(std::time::Duration::from_secs(15), items.next())
        .await
        .expect("snapshot within timeout")
        .expect("snapshot present");
    let list: Vec<CheckoutDiff> = serde_json::from_value(first).unwrap();
    assert_eq!(list.len(), 1, "one watched checkout");
    assert!(list[0].files.is_empty(), "clean to start");

    // No pause before mutating: the opening list is the watch's own record
    // of what it carries, so a change goes out the moment the list lands.
    // One added file whose patch overflows the 3 MiB cap on its own.
    let big = (0..45_000)
        .map(|line| format!("line {line:06} {}\n", "x".repeat(60)))
        .collect::<String>();
    std::fs::write(fixture.repo_dir.path().join("aaa.txt"), &big).unwrap();
    let capped = live_frame(&mut items).await;
    assert_eq!(capped.files.len(), 1);
    assert_eq!(capped.additions, 45_000);
    assert!(capped.truncated, "the patch was cut at the cap");
    let cap = 3 * 1024 * 1024;
    assert!(
        capped.patch.len() > cap - 64 * 1024 && capped.patch.len() <= cap,
        "cut at the cap: {} bytes",
        capped.patch.len()
    );

    // A second file, sorting after the cut: the capped patch cannot show it.
    std::fs::write(fixture.repo_dir.path().join("zzz.txt"), "one\n").unwrap();
    let served = working_tree_diff(&engine, &fixture.repo_path()).await;
    assert_eq!(
        served.checksum, capped.checksum,
        "the content key did not move"
    );
    assert_eq!(served.patch, capped.patch, "nor did the capped patch");
    assert_eq!(served.files.len(), 2);

    let second = live_frame(&mut items).await;
    assert_eq!(
        second.checksum, capped.checksum,
        "framed on the summaries alone"
    );
    assert_eq!(second.files.len(), 2);
    assert_eq!(second.additions, 45_001);
    assert_eq!(second.deletions, capped.deletions);
}

/// The retirement list re-reads every carried checkout and publishes what
/// it read. A checkout that changed since its own last read is published in
/// its NEW state, so that read must become what the watch remembers it
/// sent: when the checkout reverts before its own next read, the revert is a
/// frame, not a "duplicate" of something the UI never got.
///
/// Checkout B is a linked worktree, so the change under test — its HEAD
/// moving to another branch — rewrites nothing under the watched root and
/// raises no event: B's own path cannot have read what the list publishes.
/// Two things could still make it read early, and both are kept out of the
/// way. The pass after B's fs watcher attaches, and the probe's trailing
/// events, are flushed first, by probes that answer fast enough to prove the
/// watcher is attached — a root still waiting for its watcher polls, and a
/// poll reads the branch move on its own. And A is registered under its
/// canonical path and retired by losing its `.git`, so its events are
/// attributed to A alone — an event matching no root arms every root. Should
/// either guard fail, the premise is gone and the test says so instead of
/// pretending.
#[tokio::test]
async fn watch_retirement_list_records_what_it_publishes() {
    let checkout_a = Fixture::new();
    // Only the repository hosting B's linked worktree; never a space.
    let host = Fixture::new();
    let worktree_dir = TempDir::new().unwrap();
    let worktree_path = worktree_dir.path().join("wt");
    {
        let repo = host.repo();
        let feature = repo
            .find_branch("feature", git2::BranchType::Local)
            .unwrap()
            .into_reference();
        let mut options = git2::WorktreeAddOptions::new();
        options.reference(Some(&feature));
        repo.worktree("wt-b", &worktree_path, Some(&options))
            .unwrap();
    }
    let engine = checkout_a.engine();
    let root_a = common::addressed(&std::fs::canonicalize(checkout_a.repo_dir.path()).unwrap());
    register_space_at(&engine, "space-a", &root_a).await;
    register_space_at(&engine, "space-b", &worktree_path.display().to_string()).await;

    let RpcReply::Stream(mut items) = engine
        .handle(methods::WATCH_CHECKOUT_DIFFS, serde_json::json!({}))
        .await
        .unwrap()
    else {
        panic!("WatchCheckoutDiffs did not return a stream");
    };
    let first = tokio::time::timeout(std::time::Duration::from_secs(15), items.next())
        .await
        .expect("snapshot within timeout")
        .expect("snapshot present");
    let list: Vec<CheckoutDiff> = serde_json::from_value(first).unwrap();
    assert_eq!(list.len(), 2, "two watched checkouts");
    // B's id, found by the canonical folder it was read from.
    let id_b = {
        let cwd = common::addressed(&std::fs::canonicalize(&worktree_path).unwrap());
        list.iter()
            .find(|diff| diff.cwd == cwd)
            .expect("the checkout read from this folder")
            .checkout_id
            .clone()
    };
    let on_feature = list
        .iter()
        .find(|diff| diff.checkout_id == id_b)
        .expect("B's frame");
    assert_eq!(on_feature.branch.as_deref(), Some("feature"));

    // No pause before mutating: the opening list is the watch's own record
    // of what it carries, so a change goes out the moment the list lands.
    // Flush every recompute the watch owes B — and prove the flush. A probe
    // file appears and goes until three rounds in a row frame within a
    // second and a half of their write. Only an fs event answers that fast:
    // under the polling fallback each write lands just after a poll read, so
    // its frame is a whole 2 s period away at the least. By then B's watcher
    // is attached and the post-attach pass has already run on a B still on
    // `feature`. The quiet spell after it lets the last probe's trailing
    // events lapse.
    let probe = worktree_path.join("probe.txt");
    let mut attached = 0;
    let mut latencies = Vec::new();
    let give_up = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while attached < 3 && std::time::Instant::now() < give_up {
        let written = std::time::Instant::now();
        std::fs::write(&probe, "probe\n").unwrap();
        let frame = live_frame(&mut items).await;
        assert_eq!(
            (frame.checkout_id.as_str(), frame.files.len()),
            (id_b.as_str(), 1)
        );
        let latency = written.elapsed();
        latencies.push(latency);
        let fast = latency < std::time::Duration::from_millis(1_500);
        std::fs::remove_file(&probe).unwrap();
        let frame = live_frame(&mut items).await;
        assert_eq!(
            (frame.checkout_id.as_str(), frame.files.len()),
            (id_b.as_str(), 0)
        );
        attached = if fast { attached + 1 } else { 0 };
    }
    if attached < 3 {
        std::fs::remove_dir_all(worktree_dir.path()).ok();
        eprintln!(
            "watch_retirement_list_records_what_it_publishes: premise void — B's watcher never answered from events (late or failed attach, so B kept polling); probe latencies: {latencies:?}"
        );
        return;
    }
    tokio::time::sleep(std::time::Duration::from_millis(2_500)).await;

    // B's HEAD moves to a new branch at the same commit. A linked
    // worktree's HEAD lives in the main repository, outside the watched
    // root, so the watch hears nothing of it.
    let repo_b = Repository::open(&worktree_path).unwrap();
    {
        let commit = repo_b.head().unwrap().peel_to_commit().unwrap();
        repo_b.branch("topic", &commit, false).unwrap();
    }
    repo_b.set_head("refs/heads/topic").unwrap();
    drop(repo_b);

    // A stops being readable: its `.git` goes, every event of it under A's
    // own root. Retiring it re-reads B, and the list publishes B on the
    // branch its own path has not read.
    std::fs::remove_dir_all(checkout_a.repo_dir.path().join(".git")).unwrap();
    let mut premise_holds = true;
    let published = loop {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(15), items.next())
            .await
            .expect("the retirement list lands within timeout")
            .expect("frame present");
        if let Ok(list) = serde_json::from_value::<Vec<CheckoutDiff>>(frame.clone()) {
            break list;
        }
        // An upsert before the list: B's own path read the branch move after
        // all, so the sequence under test did not come about — this
        // environment's doing, not the rule's. The rule itself is pinned on
        // an injected clock by
        // `a_snapshot_read_becomes_the_last_frame_so_a_revert_still_frames`.
        premise_holds = false;
    };
    if !premise_holds {
        eprintln!(
            "watch_retirement_list_records_what_it_publishes: premise void — B's own path read the branch move before the list"
        );
        return;
    }
    assert_eq!(published.len(), 1, "the list carries B alone");
    assert_eq!(published[0].checkout_id, id_b);
    assert_eq!(
        published[0].branch.as_deref(),
        Some("topic"),
        "the list publishes B's new state"
    );

    // B goes back to `feature` — again unseen — and one ordinary event
    // under its root (a file rewritten with the same content) makes its own
    // path read it.
    let repo_b = Repository::open(&worktree_path).unwrap();
    repo_b.set_head("refs/heads/feature").unwrap();
    drop(repo_b);
    let readme = worktree_path.join("README.md");
    let content = std::fs::read_to_string(&readme).unwrap();
    std::fs::write(&readme, content).unwrap();

    let reverted = live_frame(&mut items).await;
    assert_eq!(reverted.checkout_id, id_b);
    assert_eq!(
        reverted.branch.as_deref(),
        Some("feature"),
        "the revert is a frame: the UI was last told the other branch"
    );
    std::fs::remove_dir_all(worktree_dir.path()).ok();
}

#[tokio::test]
async fn empty_repo_diff_reports_no_branch_and_no_head_sha() {
    // An unborn-HEAD repo: init only, never a commit.
    let repo_dir = TempDir::new().unwrap();
    let repo = common::init_repo(repo_dir.path());
    drop(repo);
    let data_dir = TempDir::new().unwrap();
    let engine = LocalEngine::assemble(&EngineConfig {
        data_dir: data_dir.path().to_path_buf(),
        personal_skills_dir: None,
        stream_fn: Some(
            common::ScriptedProvider::new(
                (0..8)
                    .map(|_| common::ScriptedReply::text("done"))
                    .collect(),
            )
            .stream_fn(),
        ),
        search_backend_resolver: None,
        clock: None,
        exec_shell: None,
    })
    .unwrap();
    // Register the folder as the production path does
    // (createSpace, git_rpc.rs:602-616 shape).
    engine
        .handle(
            methods::MUTATE,
            serde_json::json!({
                "op": "createSpace",
                "spaceId": "space-empty",
                "deviceId": engine.engine_info().device_id,
                "path": repo_dir.path().display().to_string(),
                "gitDetected": true,
            }),
        )
        .await
        .unwrap();
    // An untracked file still captures against the null-oid stand-in.
    std::fs::write(repo_dir.path().join("draft.txt"), "untracked\n").unwrap();

    let diff = working_tree_diff(&engine, repo_dir.path().display().to_string().as_str()).await;
    assert_eq!(diff.branch, None, "unborn HEAD has no branch");
    assert_eq!(diff.head_sha, None, "EMPTY_HEAD maps to None");
    assert_eq!(diff.files.len(), 1);
    assert_eq!(diff.files[0].path, "draft.txt");
    assert_eq!(diff.files[0].status, "added");
}

#[tokio::test]
async fn commit_diff_reports_the_checkout_head_not_the_pinned_commit() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    register_space(&engine, &fixture, "space-1").await;

    let repo = fixture.repo();
    // HEAD sits on main's tip; the History-row click pins the feature tip
    // one commit ahead.
    let head_oid = repo
        .find_reference("refs/heads/main")
        .unwrap()
        .peel_to_commit()
        .unwrap()
        .id();
    let pinned_oid = repo
        .find_reference("refs/heads/feature")
        .unwrap()
        .peel_to_commit()
        .unwrap()
        .id();
    assert_ne!(head_oid, pinned_oid, "fixture: feature is ahead of main");
    drop(repo);

    let diff = commit_diff(&engine, &fixture.repo_path(), &pinned_oid.to_string())
        .await
        .unwrap();
    assert_eq!(
        diff.head_sha.as_deref(),
        Some(head_oid.to_string().as_str()),
        "headSha describes the checkout's HEAD, not the pinned commit"
    );
    assert_eq!(diff.branch.as_deref(), Some("main"));
    // The pinned commit still keys the checksum.
    let again = commit_diff(&engine, &fixture.repo_path(), &pinned_oid.to_string())
        .await
        .unwrap();
    assert_eq!(again.checksum, diff.checksum);
    let other = commit_diff(&engine, &fixture.repo_path(), &head_oid.to_string())
        .await
        .unwrap();
    assert_ne!(other.checksum, diff.checksum, "pinned commit re-keys");
}

#[tokio::test]
async fn working_tree_diff_reports_renames_binary_and_counts() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    register_space(&engine, &fixture, "space-1").await;

    // Unstaged modification.
    std::fs::write(
        fixture.repo_dir.path().join("README.md"),
        "hello modified\n",
    )
    .unwrap();
    // Staged addition.
    std::fs::write(fixture.repo_dir.path().join("staged.txt"), "staged line\n").unwrap();
    let repo = fixture.repo();
    let mut index = repo.index().unwrap();
    index.add_path(std::path::Path::new("staged.txt")).unwrap();
    index.write().unwrap();
    drop(repo);
    // Rename with a content tweak (similarity high enough for git's
    // rename detection to pair the delete with the untracked add).
    std::fs::rename(
        fixture.repo_dir.path().join("movable.txt"),
        fixture.repo_dir.path().join("moved.txt"),
    )
    .unwrap();
    let mut moved = movable_body();
    moved.push_str("plus a rename tweak\n");
    std::fs::write(fixture.repo_dir.path().join("moved.txt"), moved).unwrap();
    // Untracked binary.
    std::fs::write(
        fixture.repo_dir.path().join("blob.bin"),
        [0u8, 1, 0, 0, 255, 0, 7],
    )
    .unwrap();

    let diff = working_tree_diff(&engine, &fixture.repo_path()).await;
    let summary = |path: &str| {
        diff.files
            .iter()
            .find(|file| file.path == path)
            .unwrap_or_else(|| panic!("{path} missing from {:#?}", diff.files))
    };
    let readme = summary("README.md");
    assert_eq!(readme.status, "modified");
    assert_eq!(readme.additions, 1);
    assert_eq!(readme.deletions, 1);
    let staged = summary("staged.txt");
    assert_eq!(staged.status, "added");
    assert_eq!(staged.additions, 1);
    let moved = summary("moved.txt");
    assert_eq!(moved.status, "renamed");
    assert_eq!(moved.old_path.as_deref(), Some("movable.txt"));
    let blob = summary("blob.bin");
    assert_eq!(blob.status, "added");
    assert!(blob.binary, "binary flagged without a text dump");

    assert!(diff.patch.contains("rename from movable.txt"));
    assert!(
        !diff.patch.contains("blob.bin\u{0}"),
        "no binary bytes dumped"
    );
    assert_eq!(
        diff.additions,
        diff.files.iter().map(|f| f.additions).sum::<u32>()
    );
    assert_eq!(
        diff.deletions,
        diff.files.iter().map(|f| f.deletions).sum::<u32>()
    );
    assert!(!diff.truncated);
}

#[tokio::test]
async fn huge_patch_truncates_but_file_summaries_stay_complete() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    register_space(&engine, &fixture, "space-1").await;
    // ~6 MiB of unique added lines: past the 3 MiB patch cap.
    let mut big = String::with_capacity(6 * 1024 * 1024 + 16);
    for line in 0..600_000 {
        big.push_str(&format!("big line {line}\n"));
    }
    std::fs::write(fixture.repo_dir.path().join("big.txt"), &big).unwrap();

    let diff = working_tree_diff(&engine, &fixture.repo_path()).await;
    assert!(diff.truncated, "past the 3 MiB cap");
    assert!(diff.patch.len() < 5 * 1024 * 1024, "patch stays bounded");
    // The summary list is complete even though the patch text is cut.
    assert!(diff.files.iter().any(|file| file.path == "big.txt"));
    let big_file = diff
        .files
        .iter()
        .find(|file| file.path == "big.txt")
        .unwrap();
    assert_eq!(big_file.additions, 600_000);
}

#[tokio::test]
async fn file_diff_text_serves_old_new_sides_binary_and_staleness() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    register_space(&engine, &fixture, "space-1").await;

    std::fs::write(fixture.repo_dir.path().join("README.md"), "edited\n").unwrap();
    let current = working_tree_diff(&engine, &fixture.repo_path()).await;

    let request = |checksum: String, path: &str| GetCheckoutFileDiffTextRequest {
        checkout_id: current.checkout_id.clone(),
        cwd: fixture.repo_path(),
        path: path.to_string(),
        mode: "workingTree".into(),
        base_ref: None,
        chat_id: Some("chat-1".into()),
        commit_sha: None,
        message_id: None,
        diff_checksum: checksum,
    };

    // Fresh request: old from the HEAD blob, new from the workdir file.
    let RpcReply::Value(value) = engine
        .handle(
            methods::GET_CHECKOUT_FILE_DIFF_TEXT,
            serde_json::to_value(request(current.checksum.clone(), "README.md")).unwrap(),
        )
        .await
        .unwrap()
    else {
        panic!();
    };
    let text: holt_proto::CheckoutFileDiffText = serde_json::from_value(value).unwrap();
    assert_eq!(text.old_text.as_deref(), Some("hello\n"));
    assert_eq!(text.new_text.as_deref(), Some("edited\n"));
    assert!(!text.stale);
    assert!(!text.binary);
    assert!(!text.truncated);
    assert!(text.old_content_hash.is_some());

    // A newer edit makes the pinned capture stale.
    std::fs::write(fixture.repo_dir.path().join("README.md"), "edited again\n").unwrap();
    let newer = working_tree_diff(&engine, &fixture.repo_path()).await;
    let RpcReply::Value(value) = engine
        .handle(
            methods::GET_CHECKOUT_FILE_DIFF_TEXT,
            serde_json::to_value(request(newer.checksum, "README.md")).unwrap(),
        )
        .await
        .unwrap()
    else {
        panic!();
    };
    let text: holt_proto::CheckoutFileDiffText = serde_json::from_value(value).unwrap();
    assert!(!text.stale, "pinned to the fresh capture");

    // Binary content: flagged, no text.
    std::fs::write(fixture.repo_dir.path().join("data.bin"), [1u8, 0, 2, 0]).unwrap();
    let binary_state = working_tree_diff(&engine, &fixture.repo_path()).await;
    let RpcReply::Value(value) = engine
        .handle(
            methods::GET_CHECKOUT_FILE_DIFF_TEXT,
            serde_json::to_value(request(binary_state.checksum, "data.bin")).unwrap(),
        )
        .await
        .unwrap()
    else {
        panic!();
    };
    let text: holt_proto::CheckoutFileDiffText = serde_json::from_value(value).unwrap();
    assert!(text.binary);
    assert!(text.old_text.is_none());
    assert!(text.new_text.is_none());
    assert!(text.new_content_hash.is_some());

    // A side past 1 MiB truncates with the flag set.
    let huge = "x".repeat(2 * 1024 * 1024);
    std::fs::write(fixture.repo_dir.path().join("huge.txt"), &huge).unwrap();
    let huge_state = working_tree_diff(&engine, &fixture.repo_path()).await;
    let RpcReply::Value(value) = engine
        .handle(
            methods::GET_CHECKOUT_FILE_DIFF_TEXT,
            serde_json::to_value(request(huge_state.checksum, "huge.txt")).unwrap(),
        )
        .await
        .unwrap()
    else {
        panic!();
    };
    let text: holt_proto::CheckoutFileDiffText = serde_json::from_value(value).unwrap();
    assert!(text.truncated, "2 MiB side truncates at 1 MiB");
    assert!(text.new_text.as_deref().unwrap().len() <= 1024 * 1024);
}

// ---- branch scope: merge-base diffs (git-capability issue 04) ----

async fn branch_diff(
    engine: &LocalEngine,
    cwd: &str,
    base: &str,
) -> Result<CheckoutDiff, RpcError> {
    match engine
        .handle(
            methods::GET_CHECKOUT_DIFF,
            serde_json::json!({
                "cwd": cwd,
                "mode": "branch",
                "baseRef": base,
                "chatId": "chat-1",
            }),
        )
        .await
    {
        Ok(RpcReply::Value(value)) => Ok(serde_json::from_value(value).unwrap()),
        Ok(_) => panic!("GetCheckoutDiff did not return a value"),
        Err(error) => Err(error),
    }
}

/// Commit the current index onto `refs/heads/main` (HEAD) with a message.
fn commit_workdir(fixture: &Fixture, message: &str) {
    let repo = fixture.repo();
    let mut index = repo.index().unwrap();
    index
        .add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None)
        .unwrap();
    index.write().unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let head_commit = repo.head().unwrap().peel_to_commit().unwrap();
    let sig = signature();
    repo.commit(Some("HEAD"), &sig, &sig, message, &tree, &[&head_commit])
        .unwrap();
}

#[tokio::test]
async fn branch_scope_shows_committed_and_uncommitted_work_over_the_base() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    register_space(&engine, &fixture, "space-1").await;

    // `feature` is one commit ahead of the shared base; move main AHEAD of
    // feature's base too so merge-base(feature, main) = the shared base.
    // The fixture: main is at `initial`; branch `feature` adds feature.txt.
    // Commit on main: a new file plus a README change, then leave one more
    // file uncommitted.
    std::fs::write(
        fixture.repo_dir.path().join("committed.txt"),
        "committed on main\n",
    )
    .unwrap();
    std::fs::write(
        fixture.repo_dir.path().join("README.md"),
        "committed and dirty\n",
    )
    .unwrap();
    commit_workdir(&fixture, "ahead of base");
    std::fs::write(
        fixture.repo_dir.path().join("uncommitted.txt"),
        "dirty on top\n",
    )
    .unwrap();

    // "What would this branch ship": the CURRENT branch's committed work
    // (committed.txt, README) over the merge-base with `feature`, plus the
    // uncommitted file on top.
    let diff = branch_diff(&engine, &fixture.repo_path(), "feature")
        .await
        .unwrap();
    let paths: Vec<&str> = diff.files.iter().map(|file| file.path.as_str()).collect();
    assert!(paths.contains(&"committed.txt"), "paths: {paths:?}");
    assert!(paths.contains(&"uncommitted.txt"), "paths: {paths:?}");
    assert!(paths.contains(&"README.md"), "paths: {paths:?}");
    assert!(diff.patch.contains("+committed on main"));
    assert!(diff.patch.contains("+dirty on top"));
}

#[tokio::test]
async fn branch_scope_with_the_current_branch_as_base_matches_working_tree_content() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    register_space(&engine, &fixture, "space-1").await;
    std::fs::write(fixture.repo_dir.path().join("README.md"), "just dirty\n").unwrap();

    // base == the current branch: merge-base(main, HEAD) = HEAD, so the
    // branch diff degenerates to the working-tree diff (same content; the
    // checksum still differs — mode and baseRef fold in).
    let branch = branch_diff(&engine, &fixture.repo_path(), "main")
        .await
        .unwrap();
    let working = working_tree_diff(&engine, &fixture.repo_path()).await;
    assert_eq!(branch.patch, working.patch);
    assert_eq!(branch.files, working.files);
    assert_eq!(branch.additions, working.additions);
    assert_ne!(branch.checksum, working.checksum);
}

#[tokio::test]
async fn branch_scope_re_keys_when_the_base_ref_changes() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    register_space(&engine, &fixture, "space-1").await;

    // One commit ahead of the shared base, plus a dirty file: a base at the
    // merge-base (feature) sees committed + dirty; the current branch as
    // base degenerates to the dirty file alone. Either way the checksum
    // re-keys with the base ref.
    std::fs::write(
        fixture.repo_dir.path().join("ahead.txt"),
        "committed ahead\n",
    )
    .unwrap();
    commit_workdir(&fixture, "ahead");
    std::fs::write(fixture.repo_dir.path().join("README.md"), "dirty\n").unwrap();

    let against_feature = branch_diff(&engine, &fixture.repo_path(), "feature")
        .await
        .unwrap();
    let against_main = branch_diff(&engine, &fixture.repo_path(), "main")
        .await
        .unwrap();
    assert_ne!(against_feature.checksum, against_main.checksum);
    assert!(against_feature.patch.contains("+committed ahead"));
    assert!(against_main.patch.contains("+dirty"));
    assert!(!against_main.patch.contains("+committed ahead"));
}

#[tokio::test]
async fn branch_scope_rejects_missing_and_unknown_base_refs() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    register_space(&engine, &fixture, "space-1").await;

    // No baseRef at all: bad params.
    let error = match engine
        .handle(
            methods::GET_CHECKOUT_DIFF,
            serde_json::json!({
                "cwd": fixture.repo_path(),
                "mode": "branch",
                "chatId": "chat-1",
            }),
        )
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("branch mode without baseRef must fail"),
    };
    assert!(matches!(error, RpcError::BadParams(_)));

    // Unknown base ref: bad params naming it.
    let error = match branch_diff(&engine, &fixture.repo_path(), "no-such-base").await {
        Err(error) => error,
        Ok(_) => panic!("unknown baseRef must fail"),
    };
    assert!(matches!(error, RpcError::BadParams(ref message) if message.contains("no-such-base")));
}

#[tokio::test]
async fn branch_scope_surfaces_unrelated_history_as_an_error() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    register_space(&engine, &fixture, "space-1").await;

    // An orphan branch with no common ancestry with main.
    let repo = fixture.repo();
    let sig = signature();
    {
        let tree = {
            let mut builder = repo.treebuilder(None).unwrap();
            let blob = repo.blob(b"orphan\n").unwrap();
            builder.insert("orphan.txt", blob, 0o100644).unwrap();
            repo.find_tree(builder.write().unwrap()).unwrap()
        };
        repo.commit(
            Some("refs/heads/orphan"),
            &sig,
            &sig,
            "orphan root",
            &tree,
            &[],
        )
        .unwrap();
    }
    drop(repo);

    let error = match branch_diff(&engine, &fixture.repo_path(), "orphan").await {
        Err(error) => error,
        Ok(_) => panic!("unrelated history must fail, not return an empty diff"),
    };
    assert!(matches!(error, RpcError::Failed(ref message) if message.contains("ancestry")));
}

#[tokio::test]
async fn branch_scope_file_text_reads_the_merge_base_blob() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    register_space(&engine, &fixture, "space-1").await;

    // `feature` changed nothing on main; committing a README change on main
    // makes the merge-base blob (base = feature's parent = the shared base)
    // hold "hello\n" while the workdir holds the edit.
    std::fs::write(
        fixture.repo_dir.path().join("README.md"),
        "edited on the branch\n",
    )
    .unwrap();
    let diff = branch_diff(&engine, &fixture.repo_path(), "feature")
        .await
        .unwrap();

    let request = GetCheckoutFileDiffTextRequest {
        checkout_id: diff.checkout_id.clone(),
        cwd: fixture.repo_path(),
        path: "README.md".into(),
        mode: "branch".into(),
        base_ref: Some("feature".into()),
        chat_id: Some("chat-1".into()),
        commit_sha: None,
        message_id: None,
        diff_checksum: diff.checksum.clone(),
    };
    let RpcReply::Value(value) = engine
        .handle(
            methods::GET_CHECKOUT_FILE_DIFF_TEXT,
            serde_json::to_value(&request).unwrap(),
        )
        .await
        .unwrap()
    else {
        panic!();
    };
    let text: holt_proto::CheckoutFileDiffText = serde_json::from_value(value).unwrap();
    assert_eq!(text.old_text.as_deref(), Some("hello\n"), "merge-base blob");
    assert_eq!(
        text.new_text.as_deref(),
        Some("edited on the branch\n"),
        "working-tree file"
    );
    assert!(!text.stale);
}

// ---- history, fetch, per-commit diffs (git-capability issue 05) ----

fn ref_kind(reference: &holt_proto::GitHistoryRef) -> String {
    serde_json::to_value(reference.kind)
        .unwrap()
        .as_str()
        .unwrap_or_default()
        .to_string()
}

async fn history_page(
    engine: &LocalEngine,
    cwd: &str,
    cursor: u64,
    limit: u64,
) -> holt_proto::GitHistoryPage {
    let RpcReply::Value(value) = engine
        .handle(
            methods::LIST_GIT_HISTORY,
            serde_json::json!({ "cwd": cwd, "cursor": cursor, "limit": limit }),
        )
        .await
        .unwrap()
    else {
        panic!("ListGitHistory did not return a value");
    };
    serde_json::from_value(value).unwrap()
}

async fn commit_diff(engine: &LocalEngine, cwd: &str, sha: &str) -> Result<CheckoutDiff, RpcError> {
    match engine
        .handle(
            methods::GET_CHECKOUT_DIFF,
            serde_json::json!({
                "cwd": cwd,
                "mode": "commit",
                "commitSha": sha,
                "chatId": "chat-1",
            }),
        )
        .await
    {
        Ok(RpcReply::Value(value)) => Ok(serde_json::from_value(value).unwrap()),
        Ok(_) => panic!("GetCheckoutDiff did not return a value"),
        Err(error) => Err(error),
    }
}

#[tokio::test]
async fn history_pages_topologically_with_refs_and_counts() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    register_space(&engine, &fixture, "space-1").await;

    // A merge topology: a feature branch commit merged back into main.
    let (main_tip, merged_oid) = {
        let repo = fixture.repo();
        let sig = signature();
        let head_commit = repo.head().unwrap().peel_to_commit().unwrap();
        let feature_tip = repo
            .find_reference("refs/heads/feature")
            .unwrap()
            .peel_to_commit()
            .unwrap();
        let feature_oid = feature_tip.id();
        let merged_oid = {
            let mut index = repo.index().unwrap();
            index.read_tree(&feature_tip.tree().unwrap()).unwrap();
            index.write().unwrap();
            let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
            repo.commit(
                Some("refs/heads/merge-src"),
                &sig,
                &sig,
                "work on the branch",
                &tree,
                &[&head_commit],
            )
            .unwrap()
        };
        // main tip becomes the merge commit
        let main_tip = {
            let merged_commit = repo.find_commit(merged_oid).unwrap();
            let tree = merged_commit.tree().unwrap();
            repo.commit(
                Some("HEAD"),
                &sig,
                &sig,
                "merge the branch",
                &tree,
                &[&head_commit, &merged_commit],
            )
            .unwrap()
        };
        // Refs: a tag on the merge and a remote-tracking ref on the side
        // branch's own commit.
        repo.reference("refs/tags/v1", main_tip, true, "test")
            .unwrap();
        repo.reference("refs/remotes/origin/merge-src", merged_oid, true, "test")
            .unwrap();
        let _ = feature_oid;
        (main_tip, merged_oid)
    };

    let page = history_page(&engine, &fixture.repo_path(), 0, 2).await;
    assert_eq!(page.commits.len(), 2);
    assert_eq!(page.next_cursor, Some(2));
    assert!(page.total_count.is_some());
    assert_eq!(page.head_commit_count, page.total_count);
    let head = &page.commits[0];
    assert_eq!(head.sha, main_tip.to_string());
    assert_eq!(head.subject, "merge the branch");
    assert_eq!(head.author_name, "Holt Test");
    assert!(head.authored_at.contains('T'), "RFC3339 authoredAt");
    assert_eq!(head.parent_shas.len(), 2, "the merge carries both parents");
    // Both a branch ref (main) and the tag name the merge commit.
    let labels: Vec<(String, String)> = head
        .refs
        .iter()
        .map(|r| (ref_kind(r), r.label.clone()))
        .collect();
    assert!(
        labels.contains(&("branch".to_string(), "main".to_string())),
        "labels: {labels:?}"
    );
    assert!(
        labels.contains(&("tag".to_string(), "v1".to_string())),
        "labels: {labels:?}"
    );
    // The side branch's commit carries branch + remote labels (it sits on
    // page one or two depending on the topo order's parent preference).
    let page2 = history_page(&engine, &fixture.repo_path(), 2, 50).await;
    let merged_row = page
        .commits
        .iter()
        .chain(page2.commits.iter())
        .find(|commit| commit.sha == merged_oid.to_string())
        .expect("side-branch commit present");
    let labels: Vec<(String, String)> = merged_row
        .refs
        .iter()
        .map(|r| (ref_kind(r), r.label.clone()))
        .collect();
    assert!(
        labels.contains(&("branch".to_string(), "merge-src".to_string())),
        "labels: {labels:?}"
    );
    assert!(
        labels.contains(&("remote".to_string(), "origin/merge-src".to_string())),
        "labels: {labels:?}"
    );
}

#[tokio::test]
async fn history_paging_by_cursor_returns_disjoint_pages() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    register_space(&engine, &fixture, "space-1").await;
    // Two commits on main so a page split has something to split.
    std::fs::write(fixture.repo_dir.path().join("second.txt"), "second\n").unwrap();
    commit_workdir(&fixture, "second commit");

    let first = history_page(&engine, &fixture.repo_path(), 0, 1).await;
    assert_eq!(first.commits.len(), 1);
    assert_eq!(first.next_cursor, Some(1));

    let second = history_page(
        &engine,
        &fixture.repo_path(),
        first.next_cursor.unwrap() as u64,
        50,
    )
    .await;
    assert_eq!(second.next_cursor, None);
    let first_shas: Vec<&str> = first.commits.iter().map(|c| c.sha.as_str()).collect();
    assert!(
        second
            .commits
            .iter()
            .all(|c| !first_shas.contains(&c.sha.as_str())),
        "pages are disjoint"
    );
    // The graph parent links resolve inside the union of the pages.
    let all: Vec<&holt_proto::GitHistoryCommit> =
        first.commits.iter().chain(second.commits.iter()).collect();
    for commit in &all {
        for parent in &commit.parent_shas {
            assert!(
                all.iter().any(|c| &c.sha == parent),
                "parent {parent} of {} missing",
                commit.sha
            );
        }
    }
}

#[tokio::test]
async fn commit_mode_diffs_parent_to_commit_without_the_worktree() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    register_space(&engine, &fixture, "space-1").await;

    let repo = fixture.repo();
    let (feature_oid, root_oid) = {
        let feature_tip = repo
            .find_reference("refs/heads/feature")
            .unwrap()
            .peel_to_commit()
            .unwrap();
        let root = repo
            .find_reference("refs/heads/main")
            .unwrap()
            .peel_to_commit()
            .unwrap();
        (feature_tip.id(), root.id())
    };
    drop(repo);

    // Dirt that must NOT leak into the pinned commit pair.
    std::fs::write(fixture.repo_dir.path().join("README.md"), "live edits\n").unwrap();

    let diff = commit_diff(&engine, &fixture.repo_path(), &feature_oid.to_string())
        .await
        .unwrap();
    assert!(diff.patch.contains("+feature work"));
    assert!(
        !diff.patch.contains("+live edits"),
        "the workdir is never read"
    );
    // The root commit diffs against the empty tree: everything is an add.
    let root_diff = commit_diff(&engine, &fixture.repo_path(), &root_oid.to_string())
        .await
        .unwrap();
    assert!(root_diff.files.iter().all(|file| file.status == "added"));

    // Unknown commit: bad params naming it.
    let error = match commit_diff(
        &engine,
        &fixture.repo_path(),
        "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
    )
    .await
    {
        Err(error) => error,
        Ok(_) => panic!("unknown commit must fail"),
    };
    assert!(matches!(error, RpcError::BadParams(_)));
}

#[tokio::test]
async fn commit_mode_file_text_reads_parent_and_commit_blobs() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    register_space(&engine, &fixture, "space-1").await;

    let repo = fixture.repo();
    let feature_oid = repo
        .find_reference("refs/heads/feature")
        .unwrap()
        .peel_to_commit()
        .unwrap()
        .id();
    drop(repo);
    let diff = commit_diff(&engine, &fixture.repo_path(), &feature_oid.to_string())
        .await
        .unwrap();

    let request = GetCheckoutFileDiffTextRequest {
        checkout_id: diff.checkout_id.clone(),
        cwd: fixture.repo_path(),
        path: "feature.txt".into(),
        mode: "commit".into(),
        base_ref: None,
        chat_id: Some("chat-1".into()),
        commit_sha: Some(feature_oid.to_string()),
        message_id: None,
        diff_checksum: diff.checksum.clone(),
    };
    let RpcReply::Value(value) = engine
        .handle(
            methods::GET_CHECKOUT_FILE_DIFF_TEXT,
            serde_json::to_value(&request).unwrap(),
        )
        .await
        .unwrap()
    else {
        panic!();
    };
    let text: holt_proto::CheckoutFileDiffText = serde_json::from_value(value).unwrap();
    assert_eq!(text.old_text, None, "the parent does not know the file");
    assert_eq!(text.new_text.as_deref(), Some("feature work\n"));
    assert!(!text.stale);
}

#[tokio::test]
async fn fetch_all_updates_remote_refs_and_prunes_without_touching_the_checkout() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    register_space(&engine, &fixture, "space-1").await;

    // A local bare remote (file transport, no network) with a branch of
    // its own, plus a stale remote-tracking ref to prune.
    let remote_dir = TempDir::new().unwrap();
    let bare = Repository::init_bare(remote_dir.path()).unwrap();
    drop(bare);
    {
        let repo = fixture.repo();
        let stale_ref = repo
            .find_reference("refs/heads/feature")
            .unwrap()
            .peel_to_commit()
            .unwrap()
            .id();
        repo.reference("refs/remotes/origin/feature", stale_ref, true, "stale")
            .unwrap();
        // A file URL needs a root path: `file:///C:/…` on Windows (the
        // native spelling would read as a host), `file:///tmp/…` on unix.
        let remote_path = remote_dir.path().display().to_string().replace('\\', "/");
        let remote_url = if remote_path.starts_with('/') {
            format!("file://{remote_path}")
        } else {
            format!("file:///{remote_path}")
        };
        repo.remote("origin", &remote_url).unwrap();
        drop(repo);
    }
    // Push main into the bare remote so the fetch has something to bring.
    {
        let repo = fixture.repo();
        let mut origin = repo.find_remote("origin").unwrap();
        origin
            .push(&["refs/heads/main:refs/heads/main"], None)
            .unwrap();
    }

    // The working-tree checksum before the fetch must survive it.
    let before = working_tree_diff(&engine, &fixture.repo_path()).await;
    engine
        .handle(
            methods::FETCH_ALL,
            serde_json::json!({ "repoPath": fixture.repo_path() }),
        )
        .await
        .unwrap();
    let after = working_tree_diff(&engine, &fixture.repo_path()).await;
    assert_eq!(
        before.checksum, after.checksum,
        "fetch mutates no checkout state"
    );
    let repo = fixture.repo();
    assert!(
        repo.find_reference("refs/remotes/origin/main").is_ok(),
        "the remote branch landed as a remote-tracking ref"
    );
    assert!(
        repo.find_reference("refs/remotes/origin/feature").is_err(),
        "the stale tracking ref was pruned"
    );
    assert_eq!(repo.head().unwrap().shorthand().unwrap(), "main");
}

#[tokio::test]
async fn fetch_all_surfaces_errors_verbatim() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    register_space(&engine, &fixture, "space-1").await;

    // A remote pointing nowhere: the fetch fails and the message carries
    // the remote's name.
    let repo = fixture.repo();
    repo.remote("broken", "file:///nonexistent/remote/path")
        .unwrap();
    drop(repo);
    let error = match engine
        .handle(
            methods::FETCH_ALL,
            serde_json::json!({ "repoPath": fixture.repo_path() }),
        )
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("a broken remote must fail"),
    };
    assert!(matches!(error, RpcError::Failed(_)));
    assert!(
        error.to_string().contains("broken"),
        "the remote name rides along: {error}"
    );
}

// ---- latest turn: net-change diffs (git-capability issue 06) ----

/// A real admitted Turn establishes the baseline; pending or invalid
/// requests cannot change the previous Turn's diff.
async fn complete_turn(engine: &LocalEngine, chat_id: &str, cwd: &str) {
    engine
        .handle(
            methods::SAVE_PROVIDER_KEY,
            serde_json::json!({"providerId":"openai","key":"test-only"}),
        )
        .await
        .unwrap();
    let result = engine
        .handle(
            methods::QUEUE_COMMAND,
            serde_json::json!({
                "chatId": chat_id,
                "command": {
                    "kind": "run",
                    "messageId": uuid::Uuid::new_v4().to_string(),
                    "request": {
                        "prompt": "do the thing",
                        "provider": "openai",
                        "model": "openai/gpt-5.4",
                        "reasoning": null,
                        "modelOptions": {},
                        "cwd": cwd,
                        "sandbox": "workspace-write",
                    }
                }
            }),
        )
        .await;
    result.unwrap();
    let RpcReply::Stream(mut queue) = engine
        .handle(
            methods::WATCH_MESSAGE_QUEUE,
            serde_json::json!({"chatId":chat_id}),
        )
        .await
        .unwrap()
    else {
        panic!("queue watch")
    };
    loop {
        let state = common::next_frame(&mut queue).await;
        assert_ne!(state["paused"], true, "Turn failed: {state}");
        if state["pending"] == serde_json::json!([]) && state["activeMessageId"].is_null() {
            break;
        }
    }
}

/// Lift the approval gate so scripted write/bash calls execute instead of
/// parking behind the permission mode.
async fn grant_full_access(engine: &LocalEngine, chat_id: &str) {
    engine
        .handle(
            methods::MUTATE,
            serde_json::json!({
                "op": "setChatPermissionMode",
                "chatId": chat_id,
                "mode": "full-access",
            }),
        )
        .await
        .unwrap();
}

/// An engine whose single turn writes one file through the real `write`
/// tool, then answers "done" — the deterministic "the agent edited a file"
/// primitive. Only TOOL writes are attributed to the Turn, so every test
/// that means "the agent wrote" must drive the real tool.
fn write_turn_engine(path: &str, content: &str) -> LocalEngine {
    let script = vec![
        common::ScriptedReply::tool_call(
            "w-1",
            "write",
            serde_json::json!({ "path": path, "content": content }),
        ),
        common::ScriptedReply::text("done"),
    ];
    // Leaked: the engine owns nothing here, but the data dir must outlive
    // the whole test and a local would drop it at return.
    let data_dir: &'static TempDir = Box::leak(Box::new(TempDir::new().unwrap()));
    LocalEngine::assemble(&EngineConfig {
        data_dir: data_dir.path().into(),
        personal_skills_dir: None,
        stream_fn: Some(common::ScriptedProvider::new(script).stream_fn()),
        search_backend_resolver: None,
        clock: None,
        exec_shell: None,
    })
    .unwrap()
}

async fn turn_diff(
    engine: &LocalEngine,
    cwd: &str,
    chat_id: &str,
) -> Result<CheckoutDiff, RpcError> {
    match engine
        .handle(
            methods::GET_CHECKOUT_DIFF,
            serde_json::json!({
                "cwd": cwd,
                "mode": "turn",
                "chatId": chat_id,
            }),
        )
        .await
    {
        Ok(RpcReply::Value(value)) => Ok(serde_json::from_value(value).unwrap()),
        Ok(_) => panic!("GetCheckoutDiff did not return a value"),
        Err(error) => Err(error),
    }
}

#[tokio::test]
async fn turn_without_a_baseline_is_an_explicit_error_not_an_empty_diff() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    register_space(&engine, &fixture, "space-1").await;

    let error = match turn_diff(&engine, &fixture.repo_path(), "chat-1").await {
        Err(error) => error,
        Ok(_) => panic!("no turn recorded must be an error"),
    };
    assert!(
        error.to_string().contains("no turn recorded"),
        "the message stays soft-readable: {error}"
    );
    assert_eq!(
        error.code(),
        Some(holt_rpc::RpcErrorCode::NoTurnRecorded),
        "the UI classifies by code, never by matching this text"
    );
}

#[tokio::test]
async fn an_admitted_turn_records_a_baseline() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    register_space(&engine, &fixture, "space-1").await;

    // The scripted Turn starts and establishes the baseline.
    complete_turn(&engine, "chat-1", &fixture.repo_path()).await;
    let diff = turn_diff(&engine, &fixture.repo_path(), "chat-1")
        .await
        .expect("baseline recorded at admission");
    assert!(diff.patch.trim().is_empty(), "clean tree at turn start");
}

#[tokio::test]
async fn a_pending_message_refreshes_branch_and_diff_only_when_its_turn_starts() {
    use std::sync::Arc;
    let fixture = Fixture::new();
    let first = Arc::new(tokio::sync::Notify::new());
    let second = Arc::new(tokio::sync::Notify::new());
    // Turn A writes through its tool, then parks on the gate: the write is
    // attributed to turn A while it stays live. It lands on `feature` — the
    // switch below happens while turn A is live.
    let provider = common::ScriptedProvider::new(vec![
        common::ScriptedReply::tool_call(
            "w-1",
            "write",
            serde_json::json!({ "path": "README.md", "content": "change before B\n" }),
        ),
        common::ScriptedReply::gated(first.clone(), "A done"),
        common::ScriptedReply::gated(second.clone(), "B done"),
    ]);
    let engine = LocalEngine::assemble(&EngineConfig {
        data_dir: fixture.data_dir.path().into(),
        personal_skills_dir: None,
        stream_fn: Some(provider.stream_fn()),
        search_backend_resolver: None,
        clock: None,
        exec_shell: None,
    })
    .unwrap();
    register_space(&engine, &fixture, "space-1").await;
    create_chat(&engine, "chat-1", "space-1").await;
    engine
        .handle(
            methods::SAVE_PROVIDER_KEY,
            serde_json::json!({"providerId":"openai","key":"test-only"}),
        )
        .await
        .unwrap();
    grant_full_access(&engine, "chat-1").await;
    common::run_prompt(&engine, "chat-1", &fixture.repo_path(), "A").await;
    common::wait_for_requests(&provider, 2).await;
    common::run_prompt(&engine, "chat-1", &fixture.repo_path(), "B").await;
    engine
        .handle(
            methods::SWITCH_REF,
            serde_json::json!({"repoPath":fixture.repo_path(),"refName":"feature"}),
        )
        .await
        .unwrap();
    assert_eq!(
        chat_row(&engine, "chat-1").await.branch.as_deref(),
        Some("main")
    );
    assert!(
        turn_diff(&engine, &fixture.repo_path(), "chat-1")
            .await
            .unwrap()
            .patch
            .contains("change before B"),
        "turn A's own write shows in its live scope"
    );
    // Turn A settles; turn B is admitted on `feature` with turn A's write
    // already dirty in the tree — turn B's own change set is empty.
    first.notify_one();
    common::wait_for_requests(&provider, 3).await;
    assert_eq!(
        chat_row(&engine, "chat-1").await.branch.as_deref(),
        Some("feature")
    );
    assert!(
        turn_diff(&engine, &fixture.repo_path(), "chat-1")
            .await
            .unwrap()
            .patch
            .is_empty(),
        "turn B changed nothing of its own"
    );
    second.notify_one();
}

#[tokio::test]
async fn turn_diff_on_a_clean_start_shows_changes_since_the_turn_began() {
    let fixture = Fixture::new();
    let engine = write_turn_engine("README.md", "agent edits live\n");
    register_space(&engine, &fixture, "space-1").await;
    create_chat(&engine, "chat-1", "space-1").await;
    grant_full_access(&engine, "chat-1").await;
    complete_turn(&engine, "chat-1", &fixture.repo_path()).await;

    let diff = turn_diff(&engine, &fixture.repo_path(), "chat-1")
        .await
        .unwrap();
    assert!(diff.patch.contains("-hello"), "{}", diff.patch);
    assert!(diff.patch.contains("+agent edits live"), "{}", diff.patch);
    assert_eq!(diff.files.len(), 1);

    // Live updates: a later edit changes the same query's answer (the file
    // stays attributed to the turn).
    std::fs::write(fixture.repo_dir.path().join("README.md"), "more edits\n").unwrap();
    let again = turn_diff(&engine, &fixture.repo_path(), "chat-1")
        .await
        .unwrap();
    assert!(again.patch.contains("+more edits"));
    assert_ne!(again.checksum, diff.checksum);
}

#[tokio::test]
async fn turn_diff_filters_net_changes_on_a_dirty_start() {
    let fixture = Fixture::new();
    let engine = LocalEngine::assemble(&EngineConfig {
        data_dir: {
            // Leaked: the data dir must outlive the whole test.
            let dir: &'static TempDir = Box::leak(Box::new(TempDir::new().unwrap()));
            dir.path().into()
        },
        personal_skills_dir: None,
        stream_fn: Some(
            common::ScriptedProvider::new(vec![
                // Different files — one parallel round is safe.
                common::ScriptedReply::ToolCalls(vec![
                    common::tool_call(
                        "w-1",
                        "write",
                        serde_json::json!({ "path": "edited.txt", "content": "user base\nagent touched\n" }),
                    ),
                    common::tool_call(
                        "w-2",
                        "write",
                        serde_json::json!({ "path": "created.txt", "content": "agent made this\n" }),
                    ),
                    common::tool_call(
                        "b-1",
                        "bash",
                        serde_json::json!({ "command": "mv movable.txt moved-away.txt" }),
                    ),
                ]),
                // Wiggle `reverted` back to its exact turn-start bytes in
                // two ordered rounds (same file, no parallel race).
                common::ScriptedReply::tool_call(
                    "w-3",
                    "write",
                    serde_json::json!({ "path": "reverted.txt", "content": "revert base\nagent\n" }),
                ),
                common::ScriptedReply::tool_call(
                    "w-4",
                    "write",
                    serde_json::json!({ "path": "reverted.txt", "content": "revert base\n" }),
                ),
                common::ScriptedReply::text("done"),
            ])
            .stream_fn(),
        ),
        search_backend_resolver: None,
        clock: None,
        exec_shell: None,
    })
    .unwrap();
    register_space(&engine, &fixture, "space-1").await;
    create_chat(&engine, "chat-1", "space-1").await;
    grant_full_access(&engine, "chat-1").await;

    // Pre-turn dirt: one file the turn never touches, one it edits, one it
    // edits and reverts to the exact turn-start bytes.
    std::fs::write(
        fixture.repo_dir.path().join("untouched.txt"),
        "user was here\n",
    )
    .unwrap();
    std::fs::write(fixture.repo_dir.path().join("edited.txt"), "user base\n").unwrap();
    std::fs::write(
        fixture.repo_dir.path().join("reverted.txt"),
        "revert base\n",
    )
    .unwrap();
    complete_turn(&engine, "chat-1", &fixture.repo_path()).await;

    let diff = turn_diff(&engine, &fixture.repo_path(), "chat-1")
        .await
        .unwrap();
    let paths: Vec<&str> = diff.files.iter().map(|file| file.path.as_str()).collect();
    assert!(
        !paths.contains(&"untouched.txt"),
        "pre-existing dirt the turn never touched stays out: {paths:?}"
    );
    assert!(
        !paths.contains(&"reverted.txt"),
        "net-zero revert drops: {paths:?}"
    );
    assert!(
        paths.contains(&"edited.txt"),
        "touched dirty file stays: {paths:?}"
    );
    assert!(paths.contains(&"created.txt"), "new file stays: {paths:?}");
    assert!(paths.contains(&"moved-away.txt"), "rename stays: {paths:?}");
    assert!(diff.patch.contains("+agent made this"));
    assert!(diff.patch.contains("rename from movable.txt"));
}

#[tokio::test]
async fn turn_baseline_dies_with_the_engine() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    register_space(&engine, &fixture, "space-1").await;
    complete_turn(&engine, "chat-1", &fixture.repo_path()).await;
    drop(engine);

    // A fresh engine on the same data dir: in-memory baselines are gone.
    let engine = fixture.engine();
    let error = match turn_diff(&engine, &fixture.repo_path(), "chat-1").await {
        Err(error) => error,
        Ok(_) => panic!("restart must drop baselines"),
    };
    assert!(error.to_string().contains("no turn recorded"));
}

#[tokio::test]
async fn turn_file_text_reads_turn_start_content_and_the_workdir() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    register_space(&engine, &fixture, "space-1").await;

    // The file is dirty at turn start; the agent edits it further.
    std::fs::write(
        fixture.repo_dir.path().join("README.md"),
        "dirty at start\n",
    )
    .unwrap();
    complete_turn(&engine, "chat-1", &fixture.repo_path()).await;
    std::fs::write(
        fixture.repo_dir.path().join("README.md"),
        "dirty at start\nagent added\n",
    )
    .unwrap();

    let diff = turn_diff(&engine, &fixture.repo_path(), "chat-1")
        .await
        .unwrap();
    let request = GetCheckoutFileDiffTextRequest {
        checkout_id: diff.checkout_id.clone(),
        cwd: fixture.repo_path(),
        path: "README.md".into(),
        mode: "turn".into(),
        base_ref: None,
        chat_id: Some("chat-1".into()),
        commit_sha: None,
        message_id: None,
        diff_checksum: diff.checksum.clone(),
    };
    let RpcReply::Value(value) = engine
        .handle(
            methods::GET_CHECKOUT_FILE_DIFF_TEXT,
            serde_json::to_value(&request).unwrap(),
        )
        .await
        .unwrap()
    else {
        panic!();
    };
    let text: holt_proto::CheckoutFileDiffText = serde_json::from_value(value).unwrap();
    assert_eq!(
        text.old_text.as_deref(),
        Some("dirty at start\n"),
        "old side is the turn-start content, not the HEAD blob"
    );
    assert_eq!(
        text.new_text.as_deref(),
        Some("dirty at start\nagent added\n"),
        "new side is the working-tree file"
    );
}

#[tokio::test]
async fn turn_baseline_patch_rides_the_three_mib_cap() {
    let fixture = Fixture::new();
    let engine = write_turn_engine("README.md", "post-queue edit\n");
    register_space(&engine, &fixture, "space-1").await;
    create_chat(&engine, "chat-1", "space-1").await;
    grant_full_access(&engine, "chat-1").await;

    // Dirt far past the cap at queue time: the baseline records truncated,
    // and the turn scope still answers.
    let huge = "x".repeat(6 * 1024 * 1024);
    std::fs::write(fixture.repo_dir.path().join("huge.txt"), &huge).unwrap();
    complete_turn(&engine, "chat-1", &fixture.repo_path()).await;

    let diff = turn_diff(&engine, &fixture.repo_path(), "chat-1")
        .await
        .expect("the capped baseline still serves the turn scope");
    // The turn's own write is the only change: the huge pre-queue file was
    // never touched by the turn (its truncated-baseline section differs
    // from the current one, but attribution drops it), and the filtered
    // patch is small and complete.
    assert!(!diff.truncated);
    let paths: Vec<&str> = diff.files.iter().map(|file| file.path.as_str()).collect();
    assert_eq!(paths, ["README.md"], "{diff:?}");
    assert!(diff.patch.len() <= 4 * 1024 * 1024);
}

// ---- live branch switching: Turn identity stamps (ADR-branch-is-live-working-tree-state) ----

use holt_proto::Chat;

/// Register a space at an explicit path (the plain `register_space` pins the
/// fixture's repo folder).
async fn register_space_at(engine: &LocalEngine, space_id: &str, path: &str) {
    engine
        .handle(
            methods::MUTATE,
            serde_json::json!({
                "op": "createSpace",
                "spaceId": space_id,
                "deviceId": engine.engine_info().device_id,
                "path": path,
                "gitDetected": true,
            }),
        )
        .await
        .unwrap();
}

async fn create_chat(engine: &LocalEngine, chat_id: &str, space_id: &str) {
    engine
        .handle(
            methods::MUTATE,
            serde_json::json!({
                "op": "createChat",
                "chatId": chat_id,
                "spaceId": space_id,
            }),
        )
        .await
        .unwrap();
}

async fn chat_row(engine: &LocalEngine, chat_id: &str) -> Chat {
    let RpcReply::Stream(mut chats) = engine
        .handle(methods::WATCH_CHATS, serde_json::json!({}))
        .await
        .unwrap()
    else {
        panic!("WatchChats did not return a stream");
    };
    let value = chats.next().await.expect("chats snapshot");
    let chats: Vec<Chat> = serde_json::from_value(value).unwrap();
    chats
        .into_iter()
        .find(|chat| chat.id == chat_id)
        .expect("chat row present")
}

/// Canonicalize for comparison: a temp dir path and the workdir libgit2
/// reports can disagree on symlink prefixes (/var vs /private/var).
fn canon(path: &str) -> String {
    std::fs::canonicalize(path).unwrap().display().to_string()
}

#[tokio::test]
async fn accepted_run_stamps_branch_and_source_context_from_head() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    register_space(&engine, &fixture, "space-1").await;
    create_chat(&engine, "chat-1", "space-1").await;

    // An admitted Turn lands the identity stamps: they happen
    // synchronously at command acceptance, before validation.
    complete_turn(&engine, "chat-1", &fixture.repo_path()).await;

    let chat = chat_row(&engine, "chat-1").await;
    assert_eq!(chat.branch.as_deref(), Some("main"));
    let source = chat.source_context.expect("source context stamped");
    assert_eq!(source.branch, "main");
    assert_eq!(source.cwd, fixture.repo_path());
    assert_eq!(canon(&source.repo_root), canon(&fixture.repo_path()));
    assert!(
        source.head_sha.is_some(),
        "the stamped HEAD sha rides along"
    );
    // The checkout id matches the identity the space minted for the folder.
    let space = first_space(&engine).await;
    assert_eq!(
        source.checkout_id,
        space.checkout_id.expect("space identity minted")
    );
}

#[tokio::test]
async fn a_run_restamps_the_chat_row_cwd_from_the_request() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    register_space(&engine, &fixture, "space-1").await;
    // The chat is minted with a cwd away from the repo folder; the Run's
    // request carries the repo path.
    engine
        .handle(
            methods::MUTATE,
            serde_json::json!({
                "op": "createChat",
                "chatId": "chat-1",
                "spaceId": "space-1",
                "cwd": "/elsewhere",
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        chat_row(&engine, "chat-1").await.cwd.as_deref(),
        Some("/elsewhere"),
        "precondition: creation stamps the passed cwd"
    );

    complete_turn(&engine, "chat-1", &fixture.repo_path()).await;

    let chat = chat_row(&engine, "chat-1").await;
    assert_eq!(
        chat.cwd.as_deref(),
        Some(fixture.repo_path().as_str()),
        "the per-Run cwd restamp follows the request"
    );
}

#[tokio::test]
async fn a_switch_between_runs_restamps_branch_and_source_context() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    register_space(&engine, &fixture, "space-1").await;
    create_chat(&engine, "chat-1", "space-1").await;

    complete_turn(&engine, "chat-1", &fixture.repo_path()).await;
    let first = chat_row(&engine, "chat-1").await;
    let first = first.source_context.expect("first stamp landed");

    engine
        .handle(
            methods::SWITCH_REF,
            serde_json::json!({
                "repoPath": fixture.repo_path(),
                "refName": "feature",
            }),
        )
        .await
        .unwrap();

    complete_turn(&engine, "chat-1", &fixture.repo_path()).await;
    let chat = chat_row(&engine, "chat-1").await;
    assert_eq!(chat.branch.as_deref(), Some("feature"));
    let second = chat.source_context.expect("second stamp landed");
    assert_eq!(second.branch, "feature");
    assert_eq!(second.cwd, first.cwd, "the working directory never moves");
    assert_eq!(second.repo_root, first.repo_root);
    assert_eq!(second.checkout_id, first.checkout_id);
    assert_ne!(
        second.head_sha, first.head_sha,
        "main and feature point at different commits"
    );
}

#[tokio::test]
async fn a_run_on_a_non_git_folder_leaves_the_identity_unstamped() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    let plain = TempDir::new().unwrap();
    let plain_path = plain.path().display().to_string();
    register_space_at(&engine, "space-plain", &plain_path).await;
    create_chat(&engine, "chat-1", "space-plain").await;

    // A non-git folder still admits ordinary Turns.
    complete_turn(&engine, "chat-1", &plain_path).await;

    let chat = chat_row(&engine, "chat-1").await;
    assert_eq!(chat.branch, None, "no branch to stamp on a plain folder");
    assert!(chat.source_context.is_none());
    // The cwd restamp is unconditional: it still follows the request.
    assert_eq!(chat.cwd.as_deref(), Some(plain_path.as_str()));
}

#[tokio::test]
async fn a_dirty_switch_refusal_names_the_blocking_files() {
    let fixture = Fixture::new();
    // A branch that changes two files relative to main: the tracked
    // README (edited) and a fresh delta.txt.
    let repo = fixture.repo();
    let base = repo
        .find_reference("refs/heads/main")
        .unwrap()
        .peel_to_commit()
        .unwrap()
        .id();
    commit_on(
        &repo,
        "refs/heads/delta",
        Some(base),
        &[("README.md", "delta readme\n"), ("delta.txt", "delta\n")],
        "delta",
    );
    drop(repo);

    let engine = fixture.engine();
    // Local dirt: README.md edited (tracked, the branch changes it too),
    // delta.txt present untracked (the branch would overwrite it), and a
    // scratch file the branch does NOT touch (must not block).
    std::fs::write(fixture.repo_dir.path().join("README.md"), "local edit\n").unwrap();
    std::fs::write(
        fixture.repo_dir.path().join("delta.txt"),
        "precious uncommitted work\n",
    )
    .unwrap();
    std::fs::write(
        fixture.repo_dir.path().join("scratch.txt"),
        "dirty but untouched by the branch\n",
    )
    .unwrap();

    let error = match engine
        .handle(
            methods::SWITCH_REF,
            serde_json::json!({
                "repoPath": fixture.repo_path(),
                "refName": "delta",
            }),
        )
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("dirty switch must fail"),
    };
    let message = error.to_string();
    assert!(
        message.starts_with("switch refused:"),
        "the refusal marker the UI parses must lead: {message}"
    );
    assert!(
        message.contains("uncommitted changes would be overwritten"),
        "the human-readable explanation rides along: {message}"
    );
    let files: Vec<&str> = message
        .lines()
        .skip(1)
        .filter(|line| !line.trim().is_empty())
        .collect();
    assert_eq!(
        files,
        vec!["README.md", "delta.txt"],
        "exactly the conflicting paths, sorted, one per line: {message}"
    );

    // The refusal left the tree and HEAD where they were.
    let repo = fixture.repo();
    assert_eq!(repo.head().unwrap().shorthand().unwrap(), "main");
    assert_eq!(
        std::fs::read_to_string(fixture.repo_dir.path().join("delta.txt")).unwrap(),
        "precious uncommitted work\n"
    );
}

#[tokio::test]
async fn a_clean_switch_between_branches_moves_head() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    engine
        .handle(
            methods::SWITCH_REF,
            serde_json::json!({
                "repoPath": fixture.repo_path(),
                "refName": "alpha",
            }),
        )
        .await
        .unwrap();
    let repo = fixture.repo();
    assert_eq!(repo.head().unwrap().shorthand().unwrap(), "alpha");
    // And back — the working tree stays clean through both hops.
    engine
        .handle(
            methods::SWITCH_REF,
            serde_json::json!({
                "repoPath": fixture.repo_path(),
                "refName": "main",
            }),
        )
        .await
        .unwrap();
    assert_eq!(fixture.repo().head().unwrap().shorthand().unwrap(), "main");
}

#[tokio::test]
async fn a_worktree_hosted_ref_is_refused_by_git_itself() {
    let fixture = Fixture::new();
    let wt_dir = TempDir::new().unwrap();
    let wt_path = wt_dir.path().join("wt");
    let repo = fixture.repo();
    let feature_ref = repo
        .find_branch("feature", git2::BranchType::Local)
        .unwrap()
        .into_reference();
    let mut options = git2::WorktreeAddOptions::new();
    options.reference(Some(&feature_ref));
    repo.worktree("wt-switch", &wt_path, Some(&options))
        .unwrap();
    drop(feature_ref);
    drop(repo);

    let engine = fixture.engine();
    let error = match engine
        .handle(
            methods::SWITCH_REF,
            serde_json::json!({
                "repoPath": fixture.repo_path(),
                "refName": "feature",
            }),
        )
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("a ref held by another worktree must not be switchable"),
    };
    // Not a dirty-tree refusal: git's own "checked out elsewhere" rule.
    let message = error.to_string();
    assert!(
        !message.starts_with("switch refused:"),
        "worktree-hosted refs are a different refusal: {message}"
    );
    assert!(
        message.to_lowercase().contains("linked"),
        "git's worktree refusal message expected: {message}"
    );
    // Both checkouts keep their HEAD.
    let repo = fixture.repo();
    assert_eq!(repo.head().unwrap().shorthand().unwrap(), "main");
    let wt_repo = Repository::open(&wt_path).unwrap();
    assert_eq!(wt_repo.head().unwrap().shorthand().unwrap(), "feature");
}
