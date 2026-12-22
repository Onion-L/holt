//! Changes section tests: the summary's named states, the section's
//! `WatchCheckoutDiffs` subscription, and the canonical working-tree Diff
//! entry the Clean/Dirty row opens.

use std::sync::Arc;

use super::*;
use crate::shell::chat_controls::tests::common::{
    ChangesEngine, attach_changes_engine, diff_frame, diff_surfaces, git_chat_row,
    make_changes_shell, mount, pump, snapshot_list, space_row,
};

/// The stats a frame variant overrides.
struct FrameStats {
    files: usize,
    additions: u32,
    deletions: u32,
    truncated: bool,
}

fn with_stats(mut frame: serde_json::Value, stats: FrameStats) -> serde_json::Value {
    frame["files"] = (0..stats.files)
        .map(|index| {
            serde_json::json!({
                "path": format!("file{index}.txt"),
                "status": "modified",
                "additions": 1,
                "deletions": 1,
            })
        })
        .collect::<Vec<_>>()
        .into();
    frame["additions"] = stats.additions.into();
    frame["deletions"] = stats.deletions.into();
    frame["truncated"] = stats.truncated.into();
    frame
}

#[test]
fn chat_controls_changes_summary_states_never_downgrade_to_clean() {
    let _locale = crate::i18n::tests::locale_lock();
    let clean = with_stats(
        diff_frame("co", "/repo", "", Some("main"), Some(&"a".repeat(40))),
        FrameStats {
            files: 0,
            additions: 0,
            deletions: 0,
            truncated: false,
        },
    );
    let clean: CheckoutDiff = serde_json::from_value(clean).expect("clean fixture");
    let dirty = with_stats(
        diff_frame("co", "/repo", "+x\n", Some("main"), Some(&"a".repeat(40))),
        FrameStats {
            files: 2,
            additions: 5,
            deletions: 3,
            truncated: true,
        },
    );
    let dirty: CheckoutDiff = serde_json::from_value(dirty).expect("dirty fixture");

    // Non-Git is a named state — even when a stale resolved frame lingers.
    assert_eq!(
        changes_summary(Some(false), true, None, Some(&dirty)),
        ChangesSummary::NotGit
    );
    // The space row itself still loading is NOT "not a repository" — a
    // git chat must not flash the non-Git state during startup.
    assert_eq!(
        changes_summary(None, false, None, None),
        ChangesSummary::Loading
    );
    // Subscribed, snapshot not yet seen: Loading.
    assert_eq!(
        changes_summary(Some(true), false, None, None),
        ChangesSummary::Loading
    );
    // Snapshot seen, no frame for this checkout: Unwatched — never clean.
    assert_eq!(
        changes_summary(Some(true), true, None, None),
        ChangesSummary::Unwatched
    );
    // A failed subscription names itself, even with frames on hand.
    assert_eq!(
        changes_summary(Some(true), true, Some("boom"), Some(&dirty)),
        ChangesSummary::WatchFailed
    );
    // Clean/Dirty follow the pane's own judgment (empty patch AND files).
    assert_eq!(
        changes_summary(Some(true), true, None, Some(&clean)),
        ChangesSummary::Clean
    );
    assert_eq!(
        changes_summary(Some(true), true, None, Some(&dirty)),
        ChangesSummary::Dirty {
            files: 2,
            additions: 5,
            deletions: 3,
            truncated: true,
        }
    );
}

#[test]
fn chat_controls_changes_branch_label_covers_detached_and_unborn() {
    let _locale = crate::i18n::tests::locale_lock();
    let on_branch = diff_frame(
        "co",
        "/repo",
        "",
        Some("feature/long-name"),
        Some(&"a".repeat(40)),
    );
    let on_branch: CheckoutDiff = serde_json::from_value(on_branch).expect("fixture");
    assert_eq!(
        changes_branch_label(&on_branch).as_deref(),
        Some("feature/long-name")
    );
    let detached = diff_frame("co", "/repo", "", None, Some("1234567abc9999"));
    let detached: CheckoutDiff = serde_json::from_value(detached).expect("fixture");
    let label = changes_branch_label(&detached).expect("detached label");
    assert!(label.contains("Detached"), "label: {label}");
    assert!(label.contains("1234567"), "short sha: {label}");
    assert!(!label.contains("1234567a"), "7 chars only: {label}");
    // Unborn HEAD (empty repo): no branch line at all, never a fabricated
    // branch.
    let unborn = diff_frame("co", "/repo", "", None, None);
    let unborn: CheckoutDiff = serde_json::from_value(unborn).expect("fixture");
    assert_eq!(changes_branch_label(&unborn), None);
}

#[test]
fn chat_controls_changes_identity_label_joins_name_and_branch() {
    let label = |name: Option<&str>, branch: Option<&str>| {
        changes_identity_label(name, branch).map(|label| label.to_string())
    };
    assert_eq!(
        label(Some("holt"), Some("feat/ui-optimization")).as_deref(),
        Some("holt · feat/ui-optimization")
    );
    assert_eq!(
        label(Some("holt"), None).as_deref(),
        Some("holt"),
        "an unborn repository names its project and nothing else"
    );
    assert_eq!(
        label(None, Some("main")).as_deref(),
        Some("main"),
        "no stray separator before the name arrives"
    );
    assert_eq!(label(None, None), None);
}

#[gpui::test]
fn chat_controls_changes_leads_with_the_name_the_sidebar_shows(cx: &mut gpui::TestAppContext) {
    let mut space = space_row("repo-space", "/work/ai-recruit/frontend", true);
    space.name = Some("frontend-dev".into());
    let (shell, _state) = make_changes_shell(
        cx,
        vec![git_chat_row(
            "repo-chat",
            "repo-space",
            Some("checkout-1"),
            "/work/ai-recruit/frontend",
        )],
        vec![space],
        true,
    );
    shell.read_with(cx, |shell, cx| {
        let state = shell.state.read(cx);
        let chat = state.selected_chat_row().expect("the selected chat");
        assert_eq!(
            chat_space_name(chat, state).as_deref(),
            Some("frontend-dev"),
            "the project's own name, not its folder"
        );
    });
}

#[test]
fn chat_controls_changes_stat_text_groups_the_totals() {
    assert_eq!(
        changes_stat_text(22_000, 10_767),
        ("+22,000".to_string(), "-10,767".to_string())
    );
    assert_eq!(
        changes_stat_text(0, 36),
        ("+0".to_string(), "-36".to_string())
    );
    assert_eq!(
        changes_stat_text(1_050_000, u32::MAX),
        ("+1,050,000".to_string(), "-4,294,967,295".to_string())
    );
}

#[gpui::test]
fn chat_controls_changes_summary_shows_live_branch_and_diff_stats(cx: &mut gpui::TestAppContext) {
    let _locale = crate::i18n::tests::locale_lock();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let engine = Arc::new(ChangesEngine::default());
    let (shell, state) = make_changes_shell(
        cx,
        vec![git_chat_row(
            "repo-chat",
            "repo-space",
            Some("checkout-1"),
            "/repo",
        )],
        vec![space_row("repo-space", "/repo", true)],
        true,
    );
    attach_changes_engine(&state, engine.clone(), &runtime, cx);
    let visual = mount(&shell, cx);
    pump(visual, &runtime);
    assert_eq!(engine.subscribers(), 1, "the summary subscribed");

    // Subscribed but the opening snapshot has not landed: Loading, no
    // clickable entry, no branch line.
    assert!(
        visual
            .debug_bounds("chat-controls-changes-section")
            .is_some()
    );
    assert!(
        visual
            .debug_bounds("chat-controls-changes-status")
            .is_some()
    );
    assert!(visual.debug_bounds("chat-controls-changes-open").is_none());
    assert!(
        visual
            .debug_bounds("chat-controls-changes-branch")
            .is_none()
    );
    assert!(
        visual
            .debug_bounds("chat-controls-changes-additions")
            .is_none(),
        "a status shows no totals"
    );
    let status = visual
        .debug_bounds("chat-controls-changes-status")
        .expect("status row");
    assert_eq!(
        status.size.height,
        px(CHANGES_ROW_HEIGHT),
        "a status fills the row's one-line shape"
    );

    // Opening list snapshot: live branch + dirty stats.
    engine.push_diff_frame(snapshot_list(vec![with_stats(
        diff_frame(
            "checkout-1",
            "/repo",
            "+added\n",
            Some("feature/x"),
            Some(&"a".repeat(40)),
        ),
        FrameStats {
            files: 2,
            additions: 5,
            deletions: 3,
            truncated: false,
        },
    )]));
    pump(visual, &runtime);
    assert!(visual.debug_bounds("chat-controls-changes-open").is_some());
    assert!(
        visual
            .debug_bounds("chat-controls-changes-branch")
            .is_some(),
        "the live branch line renders"
    );
    assert!(
        visual
            .debug_bounds("chat-controls-changes-truncated")
            .is_none()
    );
    // One row: the branch sits in the entry, the totals at its right
    // end — and the row that was Loading is the row that is Dirty, in
    // the same place at the same height.
    let row = visual
        .debug_bounds("chat-controls-changes-open")
        .expect("the row is the entry");
    assert_eq!(row.size.height, px(CHANGES_ROW_HEIGHT));
    assert_eq!(
        row.origin.y, status.origin.y,
        "Loading → Dirty moves nothing but the content"
    );
    let branch = visual
        .debug_bounds("chat-controls-changes-branch")
        .expect("the branch sits in the row");
    let additions = visual
        .debug_bounds("chat-controls-changes-additions")
        .expect("the additions total");
    let deletions = visual
        .debug_bounds("chat-controls-changes-deletions")
        .expect("the deletions total");
    for part in [&branch, &additions, &deletions] {
        assert!(
            part.is_contained_within(&row),
            "{part:?} outside the row {row:?}"
        );
    }
    assert!(
        branch.right() <= additions.origin.x && additions.right() <= deletions.origin.x,
        "the branch, then the totals"
    );
    assert!(
        row.right() - deletions.right() <= px(CHANGES_ROW_PADDING + 2.0),
        "the totals end at the row's right edge: row {row:?} deletions {deletions:?}"
    );
    shell.read_with(visual, |shell, _| {
        let diff = shell.chat_controls_changes.first().expect("folded frame");
        assert_eq!(diff.branch.as_deref(), Some("feature/x"));
        assert_eq!(diff.additions, 5);
        assert_eq!(diff.deletions, 3);
        assert_eq!(diff.files.len(), 2);
        assert!(!diff.truncated);
    });

    // A single-frame upsert with a detached HEAD: the branch line stays
    // (now the Detached + short-sha form — the pure label tests prove the
    // text) and the truncated badge appears.
    let detached_sha: String = "1234567".to_string() + &"a".repeat(33);
    assert_eq!(detached_sha.len(), 40, "full sha hex");
    engine.push_diff_frame(with_stats(
        diff_frame(
            "checkout-1",
            "/repo",
            "+added\n",
            None,
            Some(detached_sha.as_str()),
        ),
        FrameStats {
            files: 2,
            additions: 5,
            deletions: 3,
            truncated: true,
        },
    ));
    pump(visual, &runtime);
    assert!(
        visual
            .debug_bounds("chat-controls-changes-branch")
            .is_some()
    );
    assert!(
        visual
            .debug_bounds("chat-controls-changes-truncated")
            .is_some(),
        "the truncated marker renders with the frame's flag"
    );
    shell.read_with(visual, |shell, _| {
        let diff = shell.chat_controls_changes.first().expect("folded frame");
        assert_eq!(diff.branch, None, "detached");
        assert_eq!(diff.head_sha.as_deref(), Some(detached_sha.as_str()));
    });

    // The snapshot replaces the fold: a clean frame shows the clean state
    // (still openable — the empty diff is a real surface) and the
    // truncated badge and detached branch line drop.
    engine.push_diff_frame(snapshot_list(vec![with_stats(
        diff_frame(
            "checkout-1",
            "/repo",
            "",
            Some("feature/x"),
            Some(&"a".repeat(40)),
        ),
        FrameStats {
            files: 0,
            additions: 0,
            deletions: 0,
            truncated: false,
        },
    )]));
    pump(visual, &runtime);
    assert!(
        visual.debug_bounds("chat-controls-changes-open").is_some(),
        "clean still offers the (empty) diff"
    );
    assert!(
        visual
            .debug_bounds("chat-controls-changes-additions")
            .is_some()
            && visual
                .debug_bounds("chat-controls-changes-deletions")
                .is_some(),
        "a clean tree keeps both totals, at zero"
    );
    assert!(
        visual
            .debug_bounds("chat-controls-changes-truncated")
            .is_none()
    );

    // An identity-only frame — a same-commit branch switch: checksum,
    // patch, HEAD and stats unchanged, only the branch moved. The fold
    // is keyed on the checkout, not the checksum, so the label follows.
    let clean_sha = "a".repeat(40);
    let on_clean = diff_frame(
        "checkout-1",
        "/repo",
        "",
        Some("feature/x"),
        Some(clean_sha.as_str()),
    );
    let switched = diff_frame(
        "checkout-1",
        "/repo",
        "",
        Some("topic"),
        Some(clean_sha.as_str()),
    );
    assert_eq!(
        switched["checksum"], on_clean["checksum"],
        "fixture: the switch moved no content"
    );
    engine.push_diff_frame(with_stats(
        switched,
        FrameStats {
            files: 0,
            additions: 0,
            deletions: 0,
            truncated: false,
        },
    ));
    pump(visual, &runtime);
    assert!(
        visual
            .debug_bounds("chat-controls-changes-branch")
            .is_some()
    );
    shell.read_with(visual, |shell, _| {
        let diff = shell.chat_controls_changes.first().expect("folded frame");
        assert_eq!(
            diff.branch.as_deref(),
            Some("topic"),
            "the branch line follows an identity-only frame"
        );
        assert!(
            diff.patch.is_empty() && diff.files.is_empty(),
            "the content is untouched"
        );
    });
}

#[gpui::test]
fn chat_controls_changes_click_reuses_canonical_tab_without_stacking(
    cx: &mut gpui::TestAppContext,
) {
    let _locale = crate::i18n::tests::locale_lock();
    let dir = tempfile::tempdir().expect("settings tempdir");
    cx.update(|cx| {
        crate::settings::init(crate::settings::UiSettings::default(), dir.path(), cx);
        // The device preference starts expanded, as if the user opened it.
        crate::settings::update(crate::settings::SavePolicy::Immediate, cx, |settings| {
            settings.state_card_expanded = true;
        });
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let engine = Arc::new(ChangesEngine::default());
    let (shell, state) = make_changes_shell(
        cx,
        vec![git_chat_row(
            "repo-chat",
            "repo-space",
            Some("checkout-1"),
            "/repo",
        )],
        vec![space_row("repo-space", "/repo", true)],
        true,
    );
    attach_changes_engine(&state, engine.clone(), &runtime, cx);
    let visual = mount(&shell, cx);
    pump(visual, &runtime);
    engine.push_diff_frame(snapshot_list(vec![diff_frame(
        "checkout-1",
        "/repo",
        "+x\n",
        Some("main"),
        Some(&"a".repeat(40)),
    )]));
    pump(visual, &runtime);
    assert!(diff_surfaces(&shell, visual).is_empty(), "no tabs yet");

    // A pinned commit tab (the History-row click path) pre-exists.
    let commit = holt_proto::GitHistoryCommit {
        sha: "abc1234".into(),
        parent_shas: vec![],
        subject: "the pinned subject".into(),
        author_name: "a".into(),
        author_email: "a@a".into(),
        authored_at: "2026-10-10T00:00:00Z".into(),
        refs: vec![],
    };
    shell.update(visual, |shell, cx| {
        shell.add_commit_diff_surface(commit, cx)
    });
    pump(visual, &runtime);
    let pinned = diff_surfaces(&shell, visual);
    assert_eq!(pinned.len(), 1);
    assert_eq!(
        pinned[0].1, "the pinned subject",
        "commit tab keeps its title"
    );
    let pinned_id = pinned[0].0;

    // A '+'-menu Diff row opens a FRESH working-tree tab. It must never
    // enter the canonical registry — the rejected scope-scan reuse would
    // hijack exactly this tab on the first Changes click.
    shell.update(visual, |shell, cx| shell.add_diff_surface(cx));
    pump(visual, &runtime);
    let rows = diff_surfaces(&shell, visual);
    assert_eq!(rows.len(), 2, "fresh + commit");
    let fresh_id = rows
        .iter()
        .map(|(id, _)| *id)
        .find(|id| *id != pinned_id)
        .expect("the fresh working-tree tab");
    shell.read_with(visual, |shell, cx| {
        assert!(
            !shell.worktree_diff_tabs.values().any(|id| *id == fresh_id),
            "the '+' menu never registers its tab"
        );
        assert!(
            !shell.chat_controls_changes_active(cx),
            "a working-tree tab is showing, but not this row's: no active plate"
        );
    });

    // First click: the canonical working-tree tab opens next to them.
    let open = visual
        .debug_bounds("chat-controls-changes-open")
        .expect("dirty entry renders");
    visual.simulate_click(open.center(), Default::default());
    pump(visual, &runtime);
    let after_first = diff_surfaces(&shell, visual);
    assert_eq!(after_first.len(), 3, "canonical tab added once");
    let canonical_id = after_first
        .iter()
        .map(|(id, _)| *id)
        .find(|id| *id != pinned_id && *id != fresh_id)
        .expect("a new canonical id");
    shell.read_with(visual, |shell, cx| {
        assert_eq!(
            shell.panels.get(&shell.panel_key(cx)).right_active,
            RightSurface::Diff(canonical_id),
            "the canonical tab is active"
        );
        assert!(
            shell.chat_controls_changes_active(cx),
            "the row takes its active plate while its own tab shows"
        );
    });

    // Repeat clicks re-aim the SAME tab: no stacking. An open right pane
    // hides Chat Controls, so each repeat closes it and the summary
    // hears the frame again before the entry can be clicked.
    let again = snapshot_list(vec![diff_frame(
        "checkout-1",
        "/repo",
        "+x\n",
        Some("main"),
        Some(&"a".repeat(40)),
    )]);
    for _ in 0..2 {
        shell.update(visual, |shell, cx| {
            if shell.right_pane_open(cx) {
                shell.toggle_right_pane(cx);
            }
        });
        pump(visual, &runtime);
        engine.push_diff_frame(again.clone());
        pump(visual, &runtime);
        let open = visual
            .debug_bounds("chat-controls-changes-open")
            .expect("entry still renders");
        visual.simulate_click(open.center(), Default::default());
        pump(visual, &runtime);
    }
    let after_clicks = diff_surfaces(&shell, visual);
    assert_eq!(after_clicks.len(), 3, "no stacked working-tree tabs");
    assert!(
        after_clicks.iter().any(|(id, _)| *id == canonical_id),
        "the canonical tab survived"
    );
    shell.read_with(visual, |shell, cx| {
        assert_eq!(
            shell.panels.get(&shell.panel_key(cx)).right_active,
            RightSurface::Diff(canonical_id),
            "every click re-aims the canonical tab, not the '+' one"
        );
        assert_eq!(
            shell.worktree_diff_tabs.get(&shell.panel_key(cx)),
            Some(&canonical_id),
            "the registration points at the reused tab"
        );
        assert!(
            !shell.worktree_diff_tabs.values().any(|id| *id == fresh_id),
            "the '+' tab stays outside the registry"
        );
    });
    // The pinned commit tab is untouched by every click.
    assert!(
        after_clicks
            .iter()
            .any(|(id, title)| *id == pinned_id && title == "the pinned subject"),
        "History/Commit pinned tab unaffected"
    );
    // Opening the diff opened the right pane without touching the
    // persisted Chat Controls preference. The pane hides the panel.
    assert!(visual.debug_bounds("chat-controls-panel").is_none());
    visual.update(|_, cx| crate::settings::flush(cx));
    assert!(
        crate::settings::UiSettings::load(dir.path()).state_card_expanded,
        "the device preference stays expanded"
    );
    // The plate follows what is visible, not the click: another tab
    // showing or the pane closed clears it, and both restore it.
    shell.update(visual, |shell, cx| {
        shell.set_right_active(RightSurface::Diff(pinned_id), cx)
    });
    pump(visual, &runtime);
    shell.read_with(visual, |shell, cx| {
        assert!(
            !shell.chat_controls_changes_active(cx),
            "the pinned commit tab is showing"
        );
    });
    shell.update(visual, |shell, cx| {
        shell.set_right_active(RightSurface::Diff(canonical_id), cx)
    });
    pump(visual, &runtime);
    shell.update(visual, |shell, cx| shell.toggle_right_pane(cx));
    pump(visual, &runtime);
    shell.read_with(visual, |shell, cx| {
        assert_eq!(
            shell.resolved_right_active(cx),
            RightSurface::Diff(canonical_id),
            "premise: the row's tab is still the pane's pick"
        );
        assert!(
            !shell.chat_controls_changes_active(cx),
            "but a closed pane shows nothing"
        );
    });
    shell.update(visual, |shell, cx| shell.toggle_right_pane(cx));
    pump(visual, &runtime);
    shell.read_with(visual, |shell, cx| {
        assert!(
            shell.chat_controls_changes_active(cx),
            "the pane shows the row's tab again"
        );
    });

    // Closing the canonical tab clears the registration, so the next
    // click opens a FRESH tab instead of re-aiming a dead id.
    shell.update_in(visual, |shell, window, cx| {
        shell.close_right_surface(RightSurface::Diff(canonical_id), window, cx);
    });
    pump(visual, &runtime);
    assert_eq!(
        diff_surfaces(&shell, visual).len(),
        2,
        "only the pinned commit and '+' tabs remain"
    );
    shell.read_with(visual, |shell, cx| {
        assert!(
            !shell
                .worktree_diff_tabs
                .values()
                .any(|id| *id == canonical_id),
            "the registration died with its tab"
        );
        assert!(
            !shell.chat_controls_changes_active(cx),
            "and so did the active plate"
        );
    });
    shell.update(visual, |shell, cx| {
        if shell.right_pane_open(cx) {
            shell.toggle_right_pane(cx);
        }
    });
    pump(visual, &runtime);
    engine.push_diff_frame(again.clone());
    pump(visual, &runtime);
    let open = visual
        .debug_bounds("chat-controls-changes-open")
        .expect("entry still renders after the tab closed");
    visual.simulate_click(open.center(), Default::default());
    pump(visual, &runtime);
    let reopened = diff_surfaces(&shell, visual);
    assert_eq!(reopened.len(), 3, "a fresh canonical tab opened");
    assert!(
        reopened.iter().all(|(id, _)| *id != canonical_id),
        "the dead id was never re-aimed"
    );
}

#[gpui::test]
fn chat_controls_changes_clean_click_opens_the_canonical_empty_diff(cx: &mut gpui::TestAppContext) {
    let _locale = crate::i18n::tests::locale_lock();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let engine = Arc::new(ChangesEngine::default());
    let (shell, state) = make_changes_shell(
        cx,
        vec![git_chat_row(
            "repo-chat",
            "repo-space",
            Some("checkout-1"),
            "/repo",
        )],
        vec![space_row("repo-space", "/repo", true)],
        true,
    );
    attach_changes_engine(&state, engine.clone(), &runtime, cx);
    let visual = mount(&shell, cx);
    pump(visual, &runtime);
    // The opening snapshot is CLEAN (empty patch, no files). The entry
    // must still offer the diff — clean is a real surface, not a
    // disabled row (a clean entry opens the empty diff).
    engine.push_diff_frame(snapshot_list(vec![with_stats(
        diff_frame(
            "checkout-1",
            "/repo",
            "",
            Some("main"),
            Some(&"a".repeat(40)),
        ),
        FrameStats {
            files: 0,
            additions: 0,
            deletions: 0,
            truncated: false,
        },
    )]));
    pump(visual, &runtime);
    assert!(
        visual.debug_bounds("chat-controls-changes-open").is_some(),
        "clean still offers the (empty) diff"
    );
    assert!(
        visual
            .debug_bounds("chat-controls-changes-additions")
            .is_some()
            && visual
                .debug_bounds("chat-controls-changes-deletions")
                .is_some(),
        "a clean tree keeps both totals, at zero"
    );
    assert!(
        visual
            .debug_bounds("chat-controls-changes-truncated")
            .is_none()
    );
    assert_eq!(engine.subscribers(), 1, "only the summary watches");
    assert!(diff_surfaces(&shell, visual).is_empty(), "no tabs yet");

    // The clean click opens THE canonical working-tree tab.
    let open = visual
        .debug_bounds("chat-controls-changes-open")
        .expect("clean entry renders");
    visual.simulate_click(open.center(), Default::default());
    pump(visual, &runtime);
    let opened = diff_surfaces(&shell, visual);
    assert_eq!(opened.len(), 1, "one canonical tab opened");
    let working_tree = crate::changes::DiffScope::WorkingTree.label().into_owned();
    assert_eq!(
        opened[0].1, working_tree,
        "the tab is the working-tree scope"
    );
    shell.read_with(visual, |shell, cx| {
        let key = shell.panel_key(cx);
        let id = opened[0].0;
        assert_eq!(
            shell.worktree_diff_tabs.get(&key),
            Some(&id),
            "the clean click registers the canonical tab"
        );
        assert_eq!(
            shell.panels.get(&key).right_active,
            RightSurface::Diff(id),
            "the empty diff tab is active"
        );
    });
    assert_eq!(
        engine.subscribers(),
        1,
        "the summary yields while the right pane is open; the tab keeps the stream"
    );

    // Repeat clean clicks re-aim the same tab — reuse is not a
    // dirty-frame privilege. The open pane hides the entry, so each
    // repeat closes it and waits for the summary's next frame.
    let clean = snapshot_list(vec![with_stats(
        diff_frame(
            "checkout-1",
            "/repo",
            "",
            Some("main"),
            Some(&"a".repeat(40)),
        ),
        FrameStats {
            files: 0,
            additions: 0,
            deletions: 0,
            truncated: false,
        },
    )]);
    for _ in 0..2 {
        shell.update(visual, |shell, cx| {
            if shell.right_pane_open(cx) {
                shell.toggle_right_pane(cx);
            }
        });
        pump(visual, &runtime);
        engine.push_diff_frame(clean.clone());
        pump(visual, &runtime);
        let open = visual
            .debug_bounds("chat-controls-changes-open")
            .expect("entry still renders");
        visual.simulate_click(open.center(), Default::default());
        pump(visual, &runtime);
    }
    let after = diff_surfaces(&shell, visual);
    assert_eq!(after.len(), 1, "clean clicks never stack tabs");
    assert_eq!(after[0].0, opened[0].0, "the same tab was re-aimed");
}

#[gpui::test]
fn chat_controls_changes_non_git_shows_status_and_starts_no_watch(cx: &mut gpui::TestAppContext) {
    let _locale = crate::i18n::tests::locale_lock();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let engine = Arc::new(ChangesEngine::default());
    let (shell, state) = make_changes_shell(
        cx,
        vec![
            git_chat_row("chat-a", "plain-space", None, "/plain"),
            git_chat_row("chat-b", "repo-space", Some("checkout-b"), "/repo"),
        ],
        vec![
            space_row("plain-space", "/plain", false),
            space_row("repo-space", "/repo", true),
        ],
        true,
    );
    attach_changes_engine(&state, engine.clone(), &runtime, cx);
    let visual = mount(&shell, cx);
    pump(visual, &runtime);

    // chat-a lives in a non-Git space: a named status, no clickable
    // entry, no subscription, no diff tab.
    assert!(
        visual
            .debug_bounds("chat-controls-changes-section")
            .is_some()
    );
    assert!(
        visual
            .debug_bounds("chat-controls-changes-status")
            .is_some()
    );
    assert!(visual.debug_bounds("chat-controls-changes-open").is_none());
    assert!(
        visual
            .debug_bounds("chat-controls-changes-branch")
            .is_none()
    );
    assert!(
        !engine
            .recorded()
            .iter()
            .any(|(method, _)| method == methods::WATCH_CHECKOUT_DIFFS),
        "a non-Git chat never subscribes"
    );
    assert!(diff_surfaces(&shell, visual).is_empty());
    shell.read_with(visual, |shell, _| {
        assert!(shell.chat_controls_watch.is_none());
    });

    // Switch to the git chat: the (fresh) subscription resolves the
    // pushed snapshot by checkout, and branch + stats appear.
    state.update(visual, |state, cx| {
        state.select_chat(Some("chat-b".into()), cx)
    });
    pump(visual, &runtime);
    engine.push_diff_frame(snapshot_list(vec![diff_frame(
        "checkout-b",
        "/repo",
        "+x\n",
        Some("main"),
        Some(&"a".repeat(40)),
    )]));
    pump(visual, &runtime);
    assert!(visual.debug_bounds("chat-controls-changes-open").is_some());
    assert!(
        visual
            .debug_bounds("chat-controls-changes-branch")
            .is_some()
    );

    // Back to the non-Git chat: no residue — the previous chat's branch
    // and stats are gone and the subscription stopped.
    state.update(visual, |state, cx| {
        state.select_chat(Some("chat-a".into()), cx)
    });
    pump(visual, &runtime);
    assert!(
        visual
            .debug_bounds("chat-controls-changes-branch")
            .is_none()
    );
    assert!(visual.debug_bounds("chat-controls-changes-open").is_none());
    assert!(
        visual
            .debug_bounds("chat-controls-changes-status")
            .is_some()
    );
    shell.read_with(visual, |shell, _| {
        assert!(
            shell.chat_controls_changes.is_empty(),
            "no cross-chat frame residue"
        );
        assert!(shell.chat_controls_watch.is_none());
    });
    assert!(diff_surfaces(&shell, visual).is_empty());
}

#[gpui::test]
fn chat_controls_changes_long_branch_name_stays_inside_the_panel(cx: &mut gpui::TestAppContext) {
    let _locale = crate::i18n::tests::locale_lock();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let engine = Arc::new(ChangesEngine::default());
    let (shell, state) = make_changes_shell(
        cx,
        vec![git_chat_row(
            "repo-chat",
            "repo-space",
            Some("checkout-1"),
            "/repo",
        )],
        vec![space_row("repo-space", "/repo", true)],
        true,
    );
    attach_changes_engine(&state, engine.clone(), &runtime, cx);
    let visual = mount(&shell, cx);
    pump(visual, &runtime);
    // A branch name far past any sane width (a long branch name must not
    // break the panel open).
    let long_branch = format!("feature/{}", "very-long-segment-".repeat(12));
    engine.push_diff_frame(snapshot_list(vec![diff_frame(
        "checkout-1",
        "/repo",
        "+x\n",
        Some(long_branch.as_str()),
        Some(&"a".repeat(40)),
    )]));
    pump(visual, &runtime);

    let panel = visual
        .debug_bounds("chat-controls-panel")
        .expect("panel renders");
    assert!(
        panel.size.width <= px(PANEL_WIDTH),
        "the panel stays at its max width: {:?}",
        panel.size.width
    );
    let branch = visual
        .debug_bounds("chat-controls-changes-branch")
        .expect("the branch row renders");
    assert!(
        branch.origin.x >= panel.origin.x
            && branch.origin.x + branch.size.width <= panel.origin.x + panel.size.width,
        "the branch row stays inside the panel (truncated, not overflowing): row {:?} panel {:?}",
        branch,
        panel
    );
    assert!(visual.debug_bounds("chat-controls-changes-open").is_some());
}

#[gpui::test]
fn chat_controls_changes_unwatched_checkout_shows_unavailable_not_clean(
    cx: &mut gpui::TestAppContext,
) {
    let _locale = crate::i18n::tests::locale_lock();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let engine = Arc::new(ChangesEngine::default());
    let (shell, state) = make_changes_shell(
        cx,
        vec![git_chat_row(
            "gone-chat",
            "repo-space",
            Some("checkout-gone"),
            "/gone",
        )],
        vec![space_row("repo-space", "/gone", true)],
        true,
    );
    attach_changes_engine(&state, engine.clone(), &runtime, cx);
    let visual = mount(&shell, cx);

    // Loading: subscribed, the opening snapshot has not landed yet. No
    // clickable entry and no diff tab — a click now must not be able to
    // create a forever-Preparing tab.
    pump(visual, &runtime);
    assert_eq!(engine.subscribers(), 1, "the summary subscribed");
    assert!(
        visual
            .debug_bounds("chat-controls-changes-section")
            .is_some()
    );
    assert!(
        visual
            .debug_bounds("chat-controls-changes-status")
            .is_some()
    );
    assert!(visual.debug_bounds("chat-controls-changes-open").is_none());
    assert!(diff_surfaces(&shell, visual).is_empty());
    shell.read_with(visual, |shell, _| {
        assert!(!shell.chat_controls_snapshot_seen);
        assert!(shell.chat_controls_watch.is_some(), "subscribed");
    });

    // The snapshot arrives WITHOUT this checkout (the watcher skips
    // checkouts it cannot read): Unwatched — never clean.
    engine.push_diff_frame(snapshot_list(vec![diff_frame(
        "checkout-other",
        "/elsewhere",
        "+x\n",
        Some("main"),
        Some(&"a".repeat(40)),
    )]));
    pump(visual, &runtime);
    shell.read_with(visual, |shell, _| {
        assert!(shell.chat_controls_snapshot_seen, "snapshot processed");
        assert!(
            shell
                .chat_controls_changes
                .iter()
                .all(|diff| diff.checkout_id != "checkout-gone"),
            "no frame for this chat's checkout — the snapshot skipped it"
        );
    });
    assert!(
        visual
            .debug_bounds("chat-controls-changes-status")
            .is_some()
    );
    assert!(
        visual.debug_bounds("chat-controls-changes-open").is_none(),
        "the unavailable folder renders no entry"
    );
    assert!(diff_surfaces(&shell, visual).is_empty());

    // A later frame for the checkout recovers the summary — Unwatched is
    // a state, not a deadlock.
    engine.push_diff_frame(diff_frame(
        "checkout-gone",
        "/gone",
        "+back\n",
        Some("main"),
        Some(&"a".repeat(40)),
    ));
    pump(visual, &runtime);
    assert!(visual.debug_bounds("chat-controls-changes-open").is_some());
    assert!(
        visual
            .debug_bounds("chat-controls-changes-branch")
            .is_some()
    );
}

/// A list frame folds nothing when it is empty — and that is exactly
/// when the summary has to move: an EMPTY opening snapshot settles
/// Loading into Unwatched, and an empty replace-all (the engine retiring
/// a checkout that stopped being readable — `git_watch.rs`
/// `resnapshot`) withdraws the last frame's statistics and entry. A
/// re-render must never hang on the fold reporting a change.
#[gpui::test]
fn chat_controls_changes_an_empty_list_frame_still_rerenders(cx: &mut gpui::TestAppContext) {
    let _locale = crate::i18n::tests::locale_lock();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let engine = Arc::new(ChangesEngine::default());
    let (shell, state) = make_changes_shell(
        cx,
        vec![git_chat_row(
            "repo-chat",
            "repo-space",
            Some("checkout-1"),
            "/repo",
        )],
        vec![space_row("repo-space", "/repo", true)],
        true,
    );
    attach_changes_engine(&state, engine.clone(), &runtime, cx);
    let visual = mount(&shell, cx);
    pump(visual, &runtime);
    let notifies = std::rc::Rc::new(std::cell::Cell::new(0));
    let _subscription = visual.update(|_, cx| {
        cx.observe(&shell, {
            let notifies = notifies.clone();
            move |_, _| notifies.set(notifies.get() + 1)
        })
    });

    // An empty opening snapshot: nothing to fold, yet the summary has
    // left Loading for Unwatched — unavailable, so no clickable entry.
    let before = notifies.get();
    engine.push_diff_frame(snapshot_list(Vec::new()));
    pump(visual, &runtime);
    shell.read_with(visual, |shell, _| {
        assert!(shell.chat_controls_snapshot_seen)
    });
    assert!(
        notifies.get() > before,
        "the empty opening snapshot still re-renders the summary"
    );
    assert!(
        visual.debug_bounds("chat-controls-changes-open").is_none(),
        "an unavailable folder renders no entry"
    );

    // The checkout reads again and returns as a frame.
    engine.push_diff_frame(with_stats(
        diff_frame(
            "checkout-1",
            "/repo",
            "+added\n",
            Some("main"),
            Some(&"a".repeat(40)),
        ),
        FrameStats {
            files: 2,
            additions: 5,
            deletions: 3,
            truncated: false,
        },
    ));
    pump(visual, &runtime);
    assert!(visual.debug_bounds("chat-controls-changes-open").is_some());

    // Its retirement — the engine's replace-all list without it, empty
    // here — withdraws the statistics, the branch line and the entry.
    let before = notifies.get();
    engine.push_diff_frame(snapshot_list(Vec::new()));
    pump(visual, &runtime);
    assert!(notifies.get() > before, "the retirement re-renders");
    assert!(
        visual.debug_bounds("chat-controls-changes-open").is_none(),
        "the moved-away folder leaves no entry to open a diff from"
    );
    assert!(
        visual
            .debug_bounds("chat-controls-changes-branch")
            .is_none()
    );
    shell.read_with(visual, |shell, _| {
        assert!(
            shell.chat_controls_changes.is_empty(),
            "the stale frame is gone"
        );
    });
    assert!(diff_surfaces(&shell, visual).is_empty());
}

/// Closing the panel drops the summary's subscription at once: nothing
/// has to arrive on the stream for the engine to see its subscriber go.
/// The spawned watch is cancelled with its handle, which drops the
/// stream and its subscriber guard — so an idle checkout costs nothing
/// while the panel is closed.
#[gpui::test]
fn chat_controls_closing_the_panel_unsubscribes_without_waiting_for_a_frame(
    cx: &mut gpui::TestAppContext,
) {
    let _locale = crate::i18n::tests::locale_lock();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let engine = Arc::new(ChangesEngine::default());
    let (shell, state) = make_changes_shell(
        cx,
        vec![git_chat_row(
            "repo-chat",
            "repo-space",
            Some("checkout-1"),
            "/repo",
        )],
        vec![space_row("repo-space", "/repo", true)],
        true,
    );
    attach_changes_engine(&state, engine.clone(), &runtime, cx);
    let visual = mount(&shell, cx);
    pump(visual, &runtime);
    assert_eq!(engine.subscribers(), 1, "the summary subscribed");

    shell.update(visual, |shell, cx| {
        shell.set_chat_controls_expanded(false, cx)
    });
    // No frame is pushed: the pump only lets the in-memory server loop
    // (on the test's tokio runtime) see what the drop already sent.
    pump(visual, &runtime);
    assert!(
        visual.debug_bounds("chat-controls-panel").is_none(),
        "the panel closed"
    );
    assert_eq!(
        engine.subscribers(),
        0,
        "the subscription left with the panel — no frame needed"
    );

    // What the engine would push next reaches nothing: no task folds
    // frames for a closed panel.
    engine.push_diff_frame(diff_frame(
        "checkout-1",
        "/repo",
        "+late\n",
        Some("main"),
        Some(&"a".repeat(40)),
    ));
    pump(visual, &runtime);
    shell.read_with(visual, |shell, _| {
        assert!(shell.chat_controls_watch.is_none(), "no watch task");
        assert!(shell.chat_controls_changes.is_empty(), "nothing folded");
    });
}

#[gpui::test]
fn chat_controls_changes_click_makes_no_model_request_new_turn_or_draft_change(
    cx: &mut gpui::TestAppContext,
) {
    let _locale = crate::i18n::tests::locale_lock();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let engine = Arc::new(ChangesEngine::default());
    let (shell, state) = make_changes_shell(
        cx,
        vec![git_chat_row(
            "repo-chat",
            "repo-space",
            Some("checkout-1"),
            "/repo",
        )],
        vec![space_row("repo-space", "/repo", true)],
        true,
    );
    attach_changes_engine(&state, engine.clone(), &runtime, cx);
    let visual = mount(&shell, cx);
    pump(visual, &runtime);
    engine.push_diff_frame(snapshot_list(vec![diff_frame(
        "checkout-1",
        "/repo",
        "+x\n",
        Some("main"),
        Some(&"a".repeat(40)),
    )]));
    pump(visual, &runtime);

    // Prefill the Composer draft, then forget everything the attach and
    // snapshot phases recorded: only the click's own traffic counts.
    const DRAFT: &str = "a draft the diff must not touch";
    shell.update(visual, |shell, cx| {
        shell
            .composer
            .update(cx, |composer, cx| composer.test_set_draft(DRAFT, cx));
    });
    pump(visual, &runtime);
    let draft_before = shell.read_with(visual, |shell, cx| shell.composer.read(cx).test_draft(cx));
    assert_eq!(draft_before, DRAFT);
    engine.clear_calls();

    let open = visual
        .debug_bounds("chat-controls-changes-open")
        .expect("dirty entry renders");
    visual.simulate_click(open.center(), Default::default());
    pump(visual, &runtime);

    // Every call the click produced is diff-streaming or branch listing —
    // the full record proved nothing else was even attempted.
    let whitelisted = [methods::WATCH_CHECKOUT_DIFFS, methods::LIST_BRANCHES];
    let calls = engine.recorded();
    assert!(!calls.is_empty(), "the canonical tab fetched its content");
    for (method, _) in &calls {
        assert!(
            whitelisted.contains(&method.as_str()),
            "non-whitelisted call after the click: {method}"
        );
    }
    shell.read_with(visual, |shell, cx| {
        // No model request queue, no review surface, no Turn.
        assert!(state.read(cx).message_queue.is_none());
        assert!(shell.turn_reviews.is_empty());
        // The click landed on the canonical working-tree diff.
        let active = shell.panels.get(&shell.panel_key(cx)).right_active;
        assert!(
            matches!(active, RightSurface::Diff(_)),
            "right_active is a diff tab: {active:?}"
        );
    });
    assert!(visual.debug_bounds("turn-review-content").is_none());
    let draft_after = shell.read_with(visual, |shell, cx| shell.composer.read(cx).test_draft(cx));
    assert_eq!(draft_after, DRAFT, "the Composer draft is byte-identical");
}

/// A capped patch frame — the 3 MiB the engine sends for a huge diff —
/// folds and renders like any other: statistics and the truncated badge
/// straight off the frame, the entry clickable, and the patch itself
/// never parsed on the summary's side.
#[gpui::test]
fn chat_controls_changes_summary_renders_a_capped_patch_frame(cx: &mut gpui::TestAppContext) {
    let _locale = crate::i18n::tests::locale_lock();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let engine = Arc::new(ChangesEngine::default());
    let (shell, state) = make_changes_shell(
        cx,
        vec![git_chat_row(
            "repo-chat",
            "repo-space",
            Some("checkout-1"),
            "/repo",
        )],
        vec![space_row("repo-space", "/repo", true)],
        true,
    );
    attach_changes_engine(&state, engine.clone(), &runtime, cx);
    let visual = mount(&shell, cx);
    pump(visual, &runtime);

    // Past the engine's 3 MiB patch cap, as a cut hunk arrives.
    let capped = "+payload\n".repeat(400_000);
    assert!(capped.len() > 3 * 1024 * 1024);
    let bytes = capped.len();
    engine.clear_calls();
    engine.push_diff_frame(with_stats(
        diff_frame(
            "checkout-1",
            "/repo",
            &capped,
            Some("main"),
            Some(&"a".repeat(40)),
        ),
        FrameStats {
            files: 1,
            additions: 400_000,
            deletions: 0,
            truncated: true,
        },
    ));
    pump(visual, &runtime);

    assert!(
        visual
            .debug_bounds("chat-controls-changes-truncated")
            .is_some(),
        "the capped frame shows as truncated"
    );
    assert!(
        visual.debug_bounds("chat-controls-changes-open").is_some(),
        "and still opens the diff"
    );
    shell.read_with(visual, |shell, _| {
        let diff = shell.chat_controls_changes.first().expect("folded frame");
        assert_eq!(
            diff.patch.len(),
            bytes,
            "the patch rides the frame unparsed"
        );
        assert_eq!(diff.additions, 400_000);
        assert!(diff.truncated);
    });
    // Folding and rendering the capped frame sent the engine nothing.
    assert!(
        engine.recorded().is_empty(),
        "rendering a capped frame asks the engine for nothing: {:?}",
        engine.recorded()
    );
}
