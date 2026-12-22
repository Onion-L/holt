//! Panel-level tests: scope, preference, titlebar trigger, zone
//! stacking, layout avoidance, the conversation inset, scrolling, each
//! subscription against the panel's visibility, and the zones coexisting
//! in one panel.

use std::sync::{Arc, Mutex};

use common::{
    BackgroundEngine, ChangesEngine, ControlsView, attach_background_engine, attach_changes_engine,
    bg_selector, diff_frame, diff_surfaces, git_chat_row, goal, long_todos, make_changes_shell,
    make_shell, mount, plain_chat, process_row, pump, set_phase, snapshot_list, space_row,
    todo_transcript, with_process_log_window, workflow_row,
};
use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui::size;
use holt_doc::{TodoCardItem, TodoItemStatus};
use holt_proto::{ChatPlanState, GoalStatus, PermissionMode};

use super::*;
use crate::state::AppState;
use background::{BG_ROW_GAP, BG_ROW_HEIGHT};
use todo::TODO_ROW_MIN_HEIGHT;

#[gpui::test]
fn chat_controls_scope_excludes_new_chat_and_mode_drafts(cx: &mut gpui::TestAppContext) {
    let _locale = crate::i18n::tests::locale_lock();
    let mut existing = plain_chat("existing");
    existing.plan_mode = Some(ChatPlanState {
        entry_permission_mode: PermissionMode::AutoReview,
    });
    let (shell, state) = make_shell(cx, vec![existing], Vec::new(), true);
    state.update(cx, |state, _| state.selected_chat = None);
    shell.update(cx, |shell, cx| {
        let pickers = shell.composer.read(cx).pickers().clone();
        pickers.update(cx, |pickers, cx| {
            pickers.provider_mode_draft = true;
            cx.notify();
        });
        assert!(
            shell
                .render_chat_controls(&Theme::dark(), size(px(1000.0), px(700.0)), cx)
                .is_none(),
            "the new Chat canvas has no panel even with a Composer Mode draft"
        );
    });
    let (_view, visual) = cx.add_window_view(|_, cx| {
        let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
        ControlsView {
            shell: shell.clone(),
            _observe,
        }
    });
    assert!(visual.debug_bounds("chat-controls-trigger").is_none());
    assert!(visual.debug_bounds("chat-controls-panel").is_none());
    assert!(visual.debug_bounds("chat-controls-mode-section").is_none());

    shell.update(cx, |shell, cx| {
        shell.route = Route::Settings(crate::shell::SettingsSection::General);
        state.update(cx, |state, _| state.selected_chat = Some("existing".into()));
        assert!(
            shell
                .render_chat_controls(&Theme::dark(), size(px(1000.0), px(700.0)), cx)
                .is_none(),
            "an existing Chat outside the Chat route has no controls"
        );
    });
}

#[gpui::test]
fn chat_controls_preference_persists_across_chats_restart_and_status_updates(
    cx: &mut gpui::TestAppContext,
) {
    let _locale = crate::i18n::tests::locale_lock();
    let dir = tempfile::tempdir().expect("settings tempdir");
    cx.update(|cx| crate::settings::init(crate::settings::UiSettings::default(), dir.path(), cx));
    let (shell, state) = make_shell(
        cx,
        vec![plain_chat("one"), plain_chat("two")],
        Vec::new(),
        false,
    );
    let (_view, visual) = cx.add_window_view(|_, cx| {
        let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
        ControlsView {
            shell: shell.clone(),
            _observe,
        }
    });
    assert!(visual.debug_bounds("chat-controls-trigger").is_some());
    assert!(visual.debug_bounds("chat-controls-panel").is_none());

    let trigger = visual
        .debug_bounds("chat-controls-trigger")
        .expect("Titlebar trigger");
    visual.simulate_click(trigger.center(), Default::default());
    visual.run_until_parked();
    assert!(visual.debug_bounds("chat-controls-panel").is_some());
    assert!(visual.read(|cx| { crate::settings::current(cx).state_card_expanded }));

    // Clicking outside is not a close gesture.
    visual.simulate_click(gpui::point(px(700.0), px(500.0)), Default::default());
    visual.run_until_parked();
    assert!(visual.debug_bounds("chat-controls-panel").is_some());

    // Takeover avoidance is temporary and does not dirty the preference.
    shell.update(visual, |shell, cx| {
        shell.right_pane_expanded = true;
        cx.notify();
    });
    visual.run_until_parked();
    assert!(visual.debug_bounds("chat-controls-trigger").is_some());
    assert!(visual.debug_bounds("chat-controls-panel").is_none());
    assert!(visual.read(|cx| { crate::settings::current(cx).state_card_expanded }));
    shell.update(visual, |shell, cx| {
        shell.right_pane_expanded = false;
        cx.notify();
    });
    visual.run_until_parked();
    assert!(visual.debug_bounds("chat-controls-panel").is_some());

    // The left sidebar being out leaves the icon and the panel.
    shell.update(visual, |shell, cx| {
        shell.settings.sidebar_collapsed = false;
        cx.notify();
    });
    visual.run_until_parked();
    assert!(visual.debug_bounds("chat-controls-trigger").is_some());
    assert!(visual.debug_bounds("chat-controls-panel").is_some());
    assert!(visual.read(|cx| { crate::settings::current(cx).state_card_expanded }));

    // Opening the right pane hides both, and does not write the preference.
    shell.update(visual, |shell, cx| shell.toggle_right_pane(cx));
    visual.run_until_parked();
    assert!(
        visual.debug_bounds("chat-controls-trigger").is_none(),
        "no icon while the right pane is open"
    );
    assert!(visual.debug_bounds("chat-controls-panel").is_none());
    assert!(visual.read(|cx| { crate::settings::current(cx).state_card_expanded }));
    shell.update(visual, |shell, cx| shell.toggle_right_pane(cx));
    visual.run_until_parked();
    assert!(visual.debug_bounds("chat-controls-trigger").is_some());
    assert!(visual.debug_bounds("chat-controls-panel").is_some());

    state.update(visual, |state, cx| {
        state.select_chat(Some("two".into()), cx);
    });
    visual.run_until_parked();
    assert!(visual.debug_bounds("chat-controls-panel").is_some());
    visual.update(|_, cx| crate::settings::flush(cx));
    assert!(crate::settings::UiSettings::load(dir.path()).state_card_expanded);

    let trigger = visual
        .debug_bounds("chat-controls-trigger")
        .expect("Titlebar trigger closes the panel");
    visual.simulate_click(trigger.center(), Default::default());
    visual.run_until_parked();
    assert!(visual.debug_bounds("chat-controls-panel").is_none());
    visual.update(|_, cx| crate::settings::flush(cx));
    assert!(!crate::settings::UiSettings::load(dir.path()).state_card_expanded);

    // A later live-state frame neither opens the panel nor adds a
    // closed-state Goal surface.
    state.update(visual, |state, cx| {
        state.chats[1].goal = Some(goal(GoalStatus::Active, "goal-two"));
        set_phase(state, "goal-two", LoopPhase::Working);
        cx.notify();
    });
    visual.run_until_parked();
    assert!(visual.debug_bounds("chat-controls-trigger").is_some());
    assert!(visual.debug_bounds("chat-controls-goal-section").is_none());
    assert!(visual.debug_bounds("chat-controls-panel").is_none());
    assert!(!visual.read(|cx| { crate::settings::current(cx).state_card_expanded }));
}

#[gpui::test]
fn chat_controls_titlebar_icon_is_ordered_and_opens_mode_goal_todo_panel(
    cx: &mut gpui::TestAppContext,
) {
    let _locale = crate::i18n::tests::locale_lock();
    let mut chat = plain_chat("controls");
    chat.provider_mode = true;
    chat.goal = Some(goal(GoalStatus::Blocked, "blocked-goal"));
    let (shell, state) = make_shell(cx, vec![chat], todo_transcript(long_todos()), false);
    state.update(cx, |state, _| {
        set_phase(state, "blocked-goal", LoopPhase::Blocked)
    });
    #[cfg(target_os = "macos")]
    shell.update(cx, |shell, _| {
        shell.external_apps = vec![crate::shell::external_apps::ExternalApp::Finder];
    });
    // The middle zone: arm the standing process watch and feed it a
    // frame so Background renders between Changes and the state zone.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let engine = Arc::new(BackgroundEngine::default());
    attach_background_engine(&state, engine.clone(), &runtime, cx);
    let (_view, visual) = cx.add_window_view(|_, cx| {
        let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
        ControlsView {
            shell: shell.clone(),
            _observe,
        }
    });
    pump(visual, &runtime);
    engine.push_background_frame(vec![
        workflow_row("panel-run", "controls", "panel sweep", 2, 500, 1_000),
        process_row(
            "panel-proc",
            "controls",
            "sleep 30",
            Some(12),
            true,
            None,
            2_000,
        ),
    ]);
    pump(visual, &runtime);

    let trigger = visual
        .debug_bounds("chat-controls-trigger")
        .expect("Titlebar trigger");
    let terminal = visual
        .debug_bounds("toggle-terminal")
        .expect("terminal toggle");
    assert!(trigger.origin.x < terminal.origin.x);
    #[cfg(target_os = "macos")]
    {
        let opener = visual
            .debug_bounds("open-with-trigger")
            .expect("external app opener");
        assert!(opener.origin.x < trigger.origin.x);
    }
    assert!(visual.debug_bounds("chat-controls-panel").is_none());
    assert!(visual.debug_bounds("chat-controls-mode-section").is_none());
    assert!(visual.debug_bounds("chat-controls-goal-section").is_none());
    assert!(visual.debug_bounds("chat-controls-todo-section").is_none());
    assert!(visual.debug_bounds("goal-card-pill").is_none());
    assert!(visual.debug_bounds("todo-capsule-pill").is_none());

    visual.simulate_click(trigger.center(), Default::default());
    visual.run_until_parked();
    let mode = visual
        .debug_bounds("chat-controls-mode-section")
        .expect("Mode section");
    let goal = visual
        .debug_bounds("chat-controls-goal-section")
        .expect("Goal section");
    let todo = visual
        .debug_bounds("chat-controls-todo-section")
        .expect("Todo section");
    assert!(mode.origin.y < goal.origin.y && goal.origin.y < todo.origin.y);
    // No title bar: the first zone starts at the panel's top edge (the
    // 1px border aside) instead of below a "Chat Controls" header.
    let panel = visual.debug_bounds("chat-controls-panel").expect("panel");
    let changes = visual
        .debug_bounds("chat-controls-changes-section")
        .expect("Changes section");
    assert!(
        changes.origin.y <= panel.origin.y + px(2.0),
        "no header above the first zone: changes {:?} panel {:?}",
        changes,
        panel
    );
    // Three zones, top to bottom: the checkout's Changes, the chat's
    // Background work, then the conversation's own state.
    let background = visual
        .debug_bounds("chat-controls-background-section")
        .expect("Background section renders for the fed frame");
    assert!(
        changes.bottom() <= background.origin.y,
        "Background follows Changes"
    );
    // Provider Mode and a Goal never share a chat; the pair only pins
    // the whole order in one pass. The state zone is last and holds
    // every section stacked into it.
    let state = visual
        .debug_bounds("chat-controls-zone-state")
        .expect("state zone");
    assert!(
        background.bottom() <= state.origin.y,
        "the state zone is last: background {:?} state {:?}",
        background,
        state
    );
    for (what, section) in [("Mode", mode), ("Goal", goal), ("Todo", todo)] {
        assert!(
            section.origin.y >= state.origin.y && section.bottom() <= state.bottom(),
            "{what} section inside the state zone: {what:?} {:?} state {:?}",
            section,
            state
        );
    }
    assert!(visual.debug_bounds("chat-controls-zone-changes").is_some());
    assert!(
        visual
            .debug_bounds("chat-controls-zone-background")
            .is_some()
    );
    assert!(
        visual
            .debug_bounds("chat-controls-background-count")
            .is_none()
    );
    assert!(
        visual
            .debug_bounds(bg_selector("act", "panel-run"))
            .is_some(),
        "the workflow row renders in the panel"
    );
    assert!(
        visual
            .debug_bounds(bg_selector("act", "panel-proc"))
            .is_some(),
        "the process row renders in the panel"
    );
}

/// A zone with nothing to show leaves neither a group nor a rule, and
/// the state zone stacks whichever of Mode / Goal / Todo the chat has.
/// Goal turns are ordinary turns and may write todos, so a Goal and a
/// Todo list do coexist; Plan Mode and a Goal never do.

#[gpui::test]
fn chat_controls_zones_hide_when_empty_and_stack_the_chat_state(cx: &mut gpui::TestAppContext) {
    let _locale = crate::i18n::tests::locale_lock();
    let (shell, state) = make_shell(cx, vec![plain_chat("zones")], Vec::new(), true);
    let (_view, visual) = cx.add_window_view(|_, cx| {
        let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
        ControlsView {
            shell: shell.clone(),
            _observe,
        }
    });
    type Bounds = gpui::Bounds<gpui::Pixels>;
    fn inside(outer: Bounds, inner: Bounds) -> bool {
        inner.origin.x >= outer.origin.x
            && inner.origin.y >= outer.origin.y
            && inner.right() <= outer.right()
            && inner.bottom() <= outer.bottom()
    }
    fn zone(visual: &mut gpui::VisualTestContext, selector: &'static str) -> Bounds {
        visual.debug_bounds(selector).expect(selector)
    }
    fn section(visual: &mut gpui::VisualTestContext, selector: &'static str) -> Bounds {
        visual.debug_bounds(selector).expect(selector)
    }
    fn change_chat(
        visual: &mut gpui::VisualTestContext,
        state: &gpui::Entity<AppState>,
        edit: impl FnOnce(&mut Chat),
    ) {
        state.update(visual, |state, cx| {
            edit(&mut state.chats[0]);
            cx.notify();
        });
        visual.run_until_parked();
    }

    // A plain chat: Changes is the only zone.
    assert!(visual.debug_bounds("chat-controls-zone-changes").is_some());
    assert!(
        visual
            .debug_bounds("chat-controls-zone-background")
            .is_none()
    );
    assert!(visual.debug_bounds("chat-controls-zone-state").is_none());

    // A Goal opens the state zone below Changes. With no Background rows
    // the Background zone stays absent, so nothing sits between them.
    change_chat(visual, &state, |chat| {
        chat.goal = Some(goal(GoalStatus::Active, "zones-goal"));
    });
    let changes = zone(visual, "chat-controls-zone-changes");
    let state_zone = zone(visual, "chat-controls-zone-state");
    assert!(
        changes.bottom() <= state_zone.origin.y,
        "state zone below Changes"
    );
    assert!(
        visual
            .debug_bounds("chat-controls-zone-background")
            .is_none()
    );
    assert!(inside(
        state_zone,
        section(visual, "chat-controls-goal-section")
    ));
    assert!(visual.debug_bounds("chat-controls-mode-section").is_none());
    assert!(visual.debug_bounds("chat-controls-todo-section").is_none());

    // A Todo list joins the Goal inside the same zone, below it.
    state.update(visual, |state, cx| {
        state.transcript = todo_transcript(long_todos());
        cx.notify();
    });
    visual.run_until_parked();
    let state_zone = zone(visual, "chat-controls-zone-state");
    let goal = section(visual, "chat-controls-goal-section");
    let todo = section(visual, "chat-controls-todo-section");
    assert!(goal.bottom() <= todo.origin.y, "Goal above Todo");
    assert!(inside(state_zone, goal) && inside(state_zone, todo));

    // Plan Mode takes the Goal's place: Mode above the same Todo list,
    // and no Goal section or leftover slot.
    change_chat(visual, &state, |chat| {
        chat.goal = None;
        chat.plan_mode = Some(ChatPlanState {
            entry_permission_mode: PermissionMode::AutoReview,
        });
    });
    let state_zone = zone(visual, "chat-controls-zone-state");
    let mode = section(visual, "chat-controls-mode-section");
    let todo = section(visual, "chat-controls-todo-section");
    assert!(mode.bottom() <= todo.origin.y, "Mode above Todo");
    assert!(inside(state_zone, mode) && inside(state_zone, todo));
    assert!(visual.debug_bounds("chat-controls-goal-section").is_none());

    // With nothing left of the chat's state the zone is gone again.
    change_chat(visual, &state, |chat| chat.plan_mode = None);
    state.update(visual, |state, cx| {
        state.transcript = Vec::new();
        cx.notify();
    });
    visual.run_until_parked();
    assert!(visual.debug_bounds("chat-controls-zone-state").is_none());
    assert!(visual.debug_bounds("chat-controls-zone-changes").is_some());
}

#[gpui::test]
fn chat_controls_small_window_reduced_motion_and_both_themes_drop_old_cards(
    cx: &mut gpui::TestAppContext,
) {
    let _locale = crate::i18n::tests::locale_lock();
    let mut chat = plain_chat("layout-chat");
    chat.goal = Some(goal(GoalStatus::Active, "layout-goal"));
    chat.goal.as_mut().expect("Goal").text = "a very long objective ".repeat(120);
    let todos = (0..20)
        .map(|index| TodoCardItem {
            title: format!("{index}: {}", "long task title ".repeat(12)),
            status: if index == 19 {
                TodoItemStatus::InProgress
            } else {
                TodoItemStatus::Pending
            },
        })
        .collect();
    let (shell, state) = make_shell(cx, vec![chat], todo_transcript(todos), true);
    state.update(cx, |state, _| {
        set_phase(state, "layout-goal", LoopPhase::Working)
    });
    shell.update(cx, |shell, _| {
        shell.file_tree_visible = false;
    });
    cx.update(|cx| {
        cx.set_global(Theme::light());
        crate::motion::set_reduced_motion(cx, true);
    });
    // TASK-04: arm the standing process watch before mounting so the
    // background row can join the small-window assertions below.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let engine = Arc::new(BackgroundEngine::default());
    attach_background_engine(&state, engine.clone(), &runtime, cx);
    let (_view, visual) = cx.add_window_view(|_, cx| {
        let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
        ControlsView {
            shell: shell.clone(),
            _observe,
        }
    });
    visual.simulate_resize(size(px(520.0), px(360.0)));
    visual.run_until_parked();
    let panel = visual
        .debug_bounds("chat-controls-panel")
        .expect("panel remains usable at a small size");
    assert!(panel.size.width <= px(280.0));
    assert!(panel.origin.x >= px(0.0));
    assert!(panel.origin.y >= px(0.0));
    assert!(panel.bottom() <= px(360.0));
    assert!(visual.debug_bounds("chat-controls-body").is_some());
    assert!(visual.debug_bounds("chat-controls-todo-toggle").is_some());
    for old in [
        "goal-card",
        "goal-card-pill",
        "mode-card",
        "todo-capsule-pill",
        "todo-capsule-card",
    ] {
        assert!(visual.debug_bounds(old).is_none(), "old surface {old}");
    }

    // A long background command at this size, in the light theme, under
    // reduced motion: the row truncates inside the panel like every
    // other section's long text.
    pump(visual, &runtime);
    let long_name = format!(
        "{}--x={}",
        "truncated-command-segment-".repeat(10),
        "b".repeat(60)
    );
    let mut row = process_row(
        "tight",
        "layout-chat",
        "npm run dev",
        Some(3),
        true,
        None,
        1_000,
    );
    row["name"] = serde_json::Value::String(long_name);
    engine.push_background_frame(vec![row]);
    pump(visual, &runtime);
    let name = visual
        .debug_bounds("chat-controls-bg-name-tight")
        .expect("the background row renders at the small size");
    assert!(
        name.origin.x >= panel.origin.x
            && name.origin.x + name.size.width <= panel.origin.x + panel.size.width,
        "the name truncates inside the panel: name {:?} panel {:?}",
        name,
        panel
    );

    visual.update(|_, cx| {
        cx.set_global(Theme::dark());
        cx.refresh_windows();
    });
    visual.run_until_parked();
    assert!(visual.debug_bounds("chat-controls-panel").is_some());
    assert!(visual.read(crate::motion::reduced_motion));
}

#[test]
fn chat_controls_layout_avoidance_is_temporary_and_bounded() {
    assert!(!chat_controls_panel_expanded(false, false, true, 800.0));
    assert!(chat_controls_panel_expanded(true, false, true, 800.0));
    assert!(!chat_controls_panel_expanded(true, true, true, 800.0));
    // An open right pane hides the panel at any width. The left sidebar
    // is not an input here.
    assert!(!chat_controls_panel_expanded(true, false, false, 800.0));
    assert!(!chat_controls_panel_expanded(true, false, false, 10_000.0));
    // The panel shows only where it fits beside a conversation of at
    // least CHAT_PANEL_MIN; the content it pushes aside keeps that floor.
    let narrowest = CHAT_PANEL_MIN + MIN_PANEL_WIDTH;
    assert!(!chat_controls_panel_expanded(true, false, true, 200.0));
    assert!(!chat_controls_panel_expanded(
        true,
        false,
        true,
        narrowest - 1.0
    ));
    assert!(chat_controls_panel_expanded(true, false, true, narrowest));
    assert_eq!(chat_controls_panel_width(800.0), PANEL_WIDTH);
    assert_eq!(chat_controls_panel_width(CHAT_PANEL_MIN + 200.0), 200.0);
    assert_eq!(chat_controls_panel_width(narrowest), MIN_PANEL_WIDTH);
    // The window's height minus the chrome — no title bar to pay for.
    assert_eq!(chat_controls_body_max_height(200.0), 126.0);
    assert_eq!(chat_controls_body_max_height(360.0), 286.0);
    assert_eq!(chat_controls_body_max_height(2000.0), PANEL_MAX_BODY_HEIGHT);
}

/// The panel never covers the conversation: while it shows, the
/// transcript and the composer dock give up its width plus the side
/// margin and shift left; closing it hands the width back. A column too
/// narrow to spare that hides the panel — the content takes the whole
/// column again — without touching the saved open preference.

#[gpui::test]
fn chat_controls_open_panel_pushes_the_conversation_aside(cx: &mut gpui::TestAppContext) {
    let _locale = crate::i18n::tests::locale_lock();
    cx.update(|cx| {
        cx.set_global(Theme::default());
        // The inset settles at once; the tween itself runs on real time.
        crate::motion::set_reduced_motion(cx, true);
    });
    let mut chat = plain_chat("shift");
    chat.goal = Some(goal(GoalStatus::Active, "shift-goal"));
    let state = cx.new(|_| {
        let mut state = AppState::new();
        state.selected_chat = Some(chat.id.clone());
        state.chats = vec![chat];
        state.transcript = todo_transcript(long_todos());
        state
    });
    let (shell, visual) = cx.add_window_view(|_, cx| {
        let mut shell = Shell::new(
            state.clone(),
            crate::state::EngineBootConfig {
                data_dir: std::env::temp_dir(),
            },
            cx,
        );
        shell.debug_gate = Some(crate::state::GatePhase::Ready);
        // Chat Controls are offered only with the sidebar collapsed.
        shell.settings.sidebar_collapsed = true;
        shell
    });
    visual.simulate_resize(size(px(1280.0), px(800.0)));
    visual.run_until_parked();

    type Bounds = gpui::Bounds<gpui::Pixels>;
    type Visual<'a> = &'a mut gpui::VisualTestContext;
    fn bounds(visual: Visual, selector: &'static str, what: &'static str) -> Bounds {
        visual.debug_bounds(selector).expect(what)
    }
    fn width(bounds: Bounds) -> f32 {
        f32::from(bounds.size.width)
    }
    fn center_x(bounds: Bounds) -> f32 {
        f32::from(bounds.center().x)
    }
    fn click_trigger(visual: Visual) {
        let trigger = bounds(visual, "chat-controls-trigger", "Titlebar trigger");
        visual.simulate_click(trigger.center(), Default::default());
        visual.run_until_parked();
    }
    fn near(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.5
    }

    // Closed: the content owns the whole column.
    let closed_width = width(bounds(
        visual,
        "conversation-content",
        "conversation content",
    ));
    assert!(near(
        closed_width,
        width(bounds(visual, "chat-dropzone", "conversation column"))
    ));
    let closed_center = center_x(bounds(visual, "composer-column", "composer"));
    assert!(visual.debug_bounds("chat-controls-panel").is_none());

    // Opened from the Titlebar icon: the content gives up exactly the
    // panel plus its margin, so nothing lies under the panel.
    click_trigger(visual);
    let panel = bounds(visual, "chat-controls-panel", "panel");
    let pushed = bounds(visual, "conversation-content", "conversation content");
    assert!(near(
        closed_width - width(pushed),
        width(panel) + PANEL_SIDE_MARGIN
    ));
    assert!(pushed.right() <= panel.left(), "{pushed:?} vs {panel:?}");
    let shifted = bounds(visual, "composer-column", "composer");
    assert!(shifted.right() <= panel.left(), "{shifted:?} vs {panel:?}");
    assert!(
        center_x(shifted) < closed_center,
        "the composer shifts left"
    );
    assert!(shell.read_with(visual, |shell, _| shell.settings.state_card_expanded));

    // Closed again: the width comes back.
    click_trigger(visual);
    assert!(visual.debug_bounds("chat-controls-panel").is_none());
    assert!(near(
        width(bounds(
            visual,
            "conversation-content",
            "conversation content"
        )),
        closed_width
    ));
    assert!(near(
        center_x(bounds(visual, "composer-column", "composer")),
        closed_center
    ));

    // Reopened, then the window narrows past what the column can spare:
    // the panel hides and the content takes the column back, while the
    // open preference stays set.
    click_trigger(visual);
    assert!(visual.debug_bounds("chat-controls-panel").is_some());
    visual.simulate_resize(size(px(500.0), px(800.0)));
    visual.run_until_parked();
    assert!(
        visual.debug_bounds("chat-controls-panel").is_none(),
        "a column that cannot spare the panel hides it"
    );
    assert!(near(
        width(bounds(
            visual,
            "conversation-content",
            "conversation content"
        )),
        width(bounds(visual, "chat-dropzone", "conversation column"))
    ));
    assert!(shell.read_with(visual, |shell, _| shell.settings.state_card_expanded));

    // Widening again brings the panel back, pushing the content aside.
    visual.simulate_resize(size(px(1280.0), px(800.0)));
    visual.run_until_parked();
    let panel = bounds(visual, "chat-controls-panel", "panel returns");
    assert!(bounds(visual, "conversation-content", "conversation content").right() <= panel.left());
}

/// With motion on, the push-aside is a slide rather than a jump: the
/// flip arms the resize tween from the inset on screen — the closed
/// layout when the panel opens, the pushed one when it closes — and the
/// layout lands exactly on the target once the curve is over. The
/// reduced-motion companion above pins the settled geometry itself.

#[gpui::test]
fn chat_controls_open_panel_slides_the_conversation_aside(cx: &mut gpui::TestAppContext) {
    let _locale = crate::i18n::tests::locale_lock();
    cx.update(|cx| cx.set_global(Theme::default()));
    let mut chat = plain_chat("slide");
    chat.goal = Some(goal(GoalStatus::Active, "slide-goal"));
    let state = cx.new(|_| {
        let mut state = AppState::new();
        state.selected_chat = Some(chat.id.clone());
        state.chats = vec![chat];
        state
    });
    let (shell, visual) = cx.add_window_view(|_, cx| {
        let mut shell = Shell::new(
            state.clone(),
            crate::state::EngineBootConfig {
                data_dir: std::env::temp_dir(),
            },
            cx,
        );
        shell.debug_gate = Some(crate::state::GatePhase::Ready);
        // Chat Controls are offered only with the sidebar collapsed.
        shell.settings.sidebar_collapsed = true;
        shell
    });
    visual.simulate_resize(size(px(1280.0), px(800.0)));
    visual.run_until_parked();

    fn width(visual: &mut gpui::VisualTestContext, selector: &'static str) -> f32 {
        f32::from(visual.debug_bounds(selector).expect(selector).size.width)
    }
    fn near(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.5
    }
    /// Flip the open preference and read the arming frame in one pass,
    /// so no wall time can pass between arming the tween and reading it:
    /// what the frame shows, and the tween's endpoints.
    fn flip(
        shell: &gpui::Entity<Shell>,
        visual: &mut gpui::VisualTestContext,
        expanded: bool,
    ) -> (f32, f32, Option<(f32, f32)>) {
        shell.update(visual, |shell, cx| {
            let before = shell.chat_controls_inset;
            shell.set_chat_controls_expanded(expanded, cx);
            let shown = shell.chat_controls_inset_now(cx);
            (
                before,
                shown,
                shell.active_tween_endpoints(shell.chat_controls_inset_tween),
            )
        })
    }
    /// Let the resize curve run out on the wall clock, then lay out
    /// another frame (the test platform delivers no animation frames).
    fn settle(shell: &gpui::Entity<Shell>, visual: &mut gpui::VisualTestContext) {
        std::thread::sleep(
            motion::RESIZE.total().mul_f32(motion::speed_scale())
                + std::time::Duration::from_millis(40),
        );
        shell.update(visual, |_, cx| cx.notify());
        visual.run_until_parked();
    }
    fn inset(shell: &gpui::Entity<Shell>, visual: &mut gpui::VisualTestContext) -> f32 {
        shell.read_with(visual, |shell, _| shell.chat_controls_inset)
    }

    let closed = width(visual, "conversation-content");
    assert!(visual.debug_bounds("chat-controls-panel").is_none());

    // Opening arms the tween from the closed layout; the arming frame
    // still lays the content out where it was.
    let (before, shown, endpoints) = flip(&shell, visual, true);
    assert_eq!(before, 0.0);
    let (from, to) = endpoints.expect("opening arms a tween");
    assert_eq!((from, to), (0.0, PANEL_WIDTH + PANEL_SIDE_MARGIN));
    assert!(near(shown, 0.0), "the arming frame shows {shown}");
    // Past the curve the next frame lands exactly on the target.
    settle(&shell, visual);
    let panel = width(visual, "chat-controls-panel");
    let pushed = width(visual, "conversation-content");
    assert!(near(closed - pushed, panel + PANEL_SIDE_MARGIN));
    assert_eq!(inset(&shell, visual), to);

    // Closing arms from the pushed layout and hands the width back.
    let (before, shown, endpoints) = flip(&shell, visual, false);
    assert!(near(before, to));
    let (from, to) = endpoints.expect("closing arms a tween");
    assert!(near(from, before) && to == 0.0);
    assert!(near(shown, before), "the arming frame shows {shown}");
    settle(&shell, visual);
    assert!(near(width(visual, "conversation-content"), closed));
    assert!(visual.debug_bounds("chat-controls-panel").is_none());

    // Leaving the Chat view drops even a mid-flight tween, and coming
    // back settles onto the target with the preference still open,
    // instead of replaying the opening.
    let (_, _, endpoints) = flip(&shell, visual, true);
    assert!(endpoints.is_some(), "reopening arms a tween");
    state.update(visual, |state, cx| {
        state.selected_chat = None;
        cx.notify();
    });
    visual.run_until_parked();
    assert_eq!(inset(&shell, visual), 0.0);
    assert!(
        shell.read_with(visual, |shell, _| shell.chat_controls_inset_tween.is_none()),
        "no Chat view, nothing left to animate"
    );
    state.update(visual, |state, cx| {
        state.select_chat(Some("slide".into()), cx)
    });
    visual.run_until_parked();
    assert!(visual.debug_bounds("chat-controls-panel").is_some());
    assert!(near(
        inset(&shell, visual),
        width(visual, "chat-controls-panel") + PANEL_SIDE_MARGIN
    ));
    assert!(
        shell.read_with(visual, |shell, _| shell.chat_controls_inset_tween.is_none()),
        "a view that is just mounting does not replay the opening"
    );
}

/// The engine behind the five-section coexistence test: ONE client
/// serving both standing watches — the Changes summary's diff stream and
/// the attach-scoped background list — because a second attach would
/// re-point every watch the state spawned. Every call is recorded before
/// dispatch; everything beyond the two watches is UnknownMethod.
#[derive(Default)]
struct CoexistenceEngine {
    calls: Mutex<Vec<(String, serde_json::Value)>>,
    diff_txs: Mutex<Vec<mpsc::UnboundedSender<serde_json::Value>>>,
    bg_txs: Mutex<Vec<mpsc::UnboundedSender<serde_json::Value>>>,
}

impl CoexistenceEngine {
    /// Fan one diff frame out to every live diff subscriber.
    fn push_diff_frame(&self, value: serde_json::Value) {
        let txs = self.diff_txs.lock().expect("diff txs lock");
        for tx in txs.iter() {
            let _ = tx.unbounded_send(value.clone());
        }
    }

    /// Fan one background snapshot out to the standing watch.
    fn push_background_frame(&self, rows: Vec<serde_json::Value>) {
        let txs = self.bg_txs.lock().expect("background txs lock");
        for tx in txs.iter() {
            let _ = tx.unbounded_send(serde_json::Value::Array(rows.clone()));
        }
    }

    /// Live diff subscribers — a push is only deterministic once the
    /// subscription under test has registered.
    fn diff_subscribers(&self) -> usize {
        self.diff_txs.lock().expect("diff txs lock").len()
    }
}

#[async_trait::async_trait]
impl holt_rpc::RpcService for CoexistenceEngine {
    async fn handle(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<holt_rpc::RpcReply, holt_rpc::RpcError> {
        self.calls
            .lock()
            .expect("recorded RPC lock")
            .push((method.to_string(), params.clone()));
        match method {
            methods::WATCH_CHECKOUT_DIFFS => {
                let (tx, rx) = mpsc::unbounded();
                self.diff_txs.lock().expect("diff txs lock").push(tx);
                Ok(holt_rpc::RpcReply::Stream(rx.boxed()))
            }
            methods::WATCH_BACKGROUND_PROCESSES => {
                let (tx, rx) = mpsc::unbounded();
                self.bg_txs.lock().expect("background txs lock").push(tx);
                Ok(holt_rpc::RpcReply::Stream(rx.boxed()))
            }
            _ => Err(holt_rpc::RpcError::UnknownMethod(method.to_string())),
        }
    }
}

fn attach_coexistence_engine(
    state: &gpui::Entity<AppState>,
    engine: Arc<CoexistenceEngine>,
    runtime: &tokio::runtime::Runtime,
    cx: &mut gpui::TestAppContext,
) {
    let client = {
        let _guard = runtime.enter();
        holt_rpc::memory_client(engine)
    };
    state.update(cx, |state, cx| state.attach_test_engine(client, cx));
}

#[gpui::test]
fn chat_controls_changes_named_states_leave_the_other_sections_intact(
    cx: &mut gpui::TestAppContext,
) {
    let _locale = crate::i18n::tests::locale_lock();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let engine = Arc::new(CoexistenceEngine::default());
    // Two chats over the same shared Todo transcript, both carrying an
    // active Mode and a Blocked Goal: chat-plain lives in a non-Git
    // space (NotGit), chat-unwatched is a git chat whose checkout the
    // snapshot never carries (Unwatched).
    let mut plain = git_chat_row("chat-plain", "plain-space", None, "/plain");
    plain.provider_mode = true;
    plain.goal = Some(goal(GoalStatus::Blocked, "coexist-goal"));
    let mut unwatched = git_chat_row(
        "chat-unwatched",
        "repo-space",
        Some("checkout-gone"),
        "/repo",
    );
    unwatched.provider_mode = true;
    unwatched.goal = Some(goal(GoalStatus::Blocked, "coexist-goal"));
    let (shell, state) = make_changes_shell(
        cx,
        vec![plain, unwatched],
        vec![
            space_row("plain-space", "/plain", false),
            space_row("repo-space", "/repo", true),
        ],
        true,
    );
    state.update(cx, |state, _| {
        state.transcript = todo_transcript(long_todos());
        set_phase(state, "coexist-goal", LoopPhase::Blocked);
    });
    attach_coexistence_engine(&state, engine.clone(), &runtime, cx);
    let visual = mount(&shell, cx);
    pump(visual, &runtime);
    engine.push_background_frame(vec![
        workflow_row("plain-run", "chat-plain", "plain sweep", 2, 500, 1_000),
        process_row(
            "plain-proc",
            "chat-plain",
            "sleep 30",
            Some(7),
            true,
            None,
            2_000,
        ),
    ]);
    pump(visual, &runtime);

    // NotGit: the named status co-renders with Mode / Goal / Todo /
    // Background, subscribes nothing, and creates no diff.
    assert!(
        visual
            .debug_bounds("chat-controls-changes-status")
            .is_some(),
        "the non-Git status line renders"
    );
    assert!(visual.debug_bounds("chat-controls-changes-open").is_none());
    assert_eq!(
        engine.diff_subscribers(),
        0,
        "a non-Git chat never subscribes the diff watch"
    );
    assert!(diff_surfaces(&shell, visual).is_empty(), "no diff tab");
    assert!(visual.debug_bounds("chat-controls-mode-section").is_some());
    assert!(visual.debug_bounds("chat-controls-goal-section").is_some());
    assert!(visual.debug_bounds("chat-controls-todo-section").is_some());
    assert!(
        visual
            .debug_bounds("chat-controls-background-section")
            .is_some()
    );
    for id in ["plain-run", "plain-proc"] {
        assert!(
            visual.debug_bounds(bg_selector("act", id)).is_some(),
            "background row {id} renders beside the non-Git status"
        );
    }

    // Switch to the git chat whose checkout the snapshot skips —
    // Unwatched — and the other sections keep rendering their content.
    // `select_chat` clears the transcript and the queue (they belong to
    // the chat we are leaving), so the fixture re-feeds both afterwards
    // to stand in for the new chat's replay.
    state.update(visual, |state, cx| {
        state.select_chat(Some("chat-unwatched".into()), cx);
        state.transcript = todo_transcript(long_todos());
        set_phase(state, "coexist-goal", LoopPhase::Blocked);
    });
    pump(visual, &runtime);
    assert_eq!(
        engine.diff_subscribers(),
        1,
        "the git chat's summary subscribed"
    );
    engine.push_background_frame(vec![workflow_row(
        "unwatched-run",
        "chat-unwatched",
        "unwatched sweep",
        1,
        250,
        3_000,
    )]);
    pump(visual, &runtime);
    assert!(
        visual
            .debug_bounds(bg_selector("act", "plain-run"))
            .is_none(),
        "the previous chat's rows do not survive the switch"
    );
    engine.push_diff_frame(snapshot_list(vec![diff_frame(
        "checkout-other",
        "/elsewhere",
        "+x\n",
        Some("main"),
        Some(&"a".repeat(40)),
    )]));
    pump(visual, &runtime);
    assert!(
        visual
            .debug_bounds("chat-controls-changes-status")
            .is_some(),
        "the unavailable status line renders"
    );
    assert!(
        visual.debug_bounds("chat-controls-changes-open").is_none(),
        "the unavailable folder renders no entry"
    );
    assert!(
        diff_surfaces(&shell, visual).is_empty(),
        "still no diff tab"
    );
    assert!(visual.debug_bounds("chat-controls-mode-section").is_some());
    assert!(visual.debug_bounds("chat-controls-goal-section").is_some());
    assert!(visual.debug_bounds("chat-controls-todo-section").is_some());
    assert!(
        visual
            .debug_bounds("chat-controls-background-section")
            .is_some()
    );
    assert!(
        visual
            .debug_bounds(bg_selector("act", "unwatched-run"))
            .is_some(),
        "the new chat's workflow row renders beside the unavailable status"
    );
}

/// Unmounting the view takes the summary's subscription with it: the
/// watch task dies with the Shell, its receiver with it, and the server
/// sees the cancel at once — no frame needed.
#[gpui::test]
fn chat_controls_unmounting_the_view_unsubscribes(cx: &mut gpui::TestAppContext) {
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

    // The test's handle was the last reference outside the view.
    drop(shell);
    visual.update(|window, _| window.remove_window());
    pump(visual, &runtime);

    assert_eq!(
        engine.subscribers(),
        0,
        "the view going took the subscription with it"
    );
}

/// The right pane opening takes Chat Controls off the table: with the
/// panel's preference open and the left sidebar out, the panel hides,
/// the Titlebar icon that opens it goes with it, and the Changes
/// summary's watch is gone on the engine's side. Closing the right pane
/// brings both back — nothing under the panel, the chat keeping its
/// minimum — and no step writes the open preference. The left sidebar
/// stays out the whole time.
#[gpui::test]
fn chat_controls_yield_while_the_right_pane_is_open(cx: &mut gpui::TestAppContext) {
    let _locale = crate::i18n::tests::locale_lock();
    cx.update(|cx| {
        cx.set_global(Theme::default());
        crate::motion::set_reduced_motion(cx, true);
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let engine = Arc::new(ChangesEngine::default());
    let state = cx.new(|_| {
        let mut state = AppState::new();
        state.selected_chat = Some("wide".into());
        state.chats = vec![git_chat_row(
            "wide",
            "repo-space",
            Some("checkout-wide"),
            "/wide",
        )];
        state.spaces = vec![space_row("repo-space", "/wide", true)];
        state
    });
    attach_changes_engine(&state, engine.clone(), &runtime, cx);
    let (shell, visual) = cx.add_window_view(|_, cx| {
        let mut shell = Shell::new(
            state.clone(),
            crate::state::EngineBootConfig {
                data_dir: std::env::temp_dir(),
            },
            cx,
        );
        shell.debug_gate = Some(crate::state::GatePhase::Ready);
        shell.active_chat = "wide".into();
        shell.settings.sidebar_collapsed = false;
        shell.settings.state_card_expanded = true;
        shell
    });
    visual.simulate_resize(size(px(1_800.0), px(900.0)));
    visual.run_until_parked();

    fn width(bounds: gpui::Bounds<gpui::Pixels>) -> f32 {
        f32::from(bounds.size.width)
    }
    fn near(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.5
    }
    fn content_and_column(
        visual: &mut gpui::VisualTestContext,
    ) -> (gpui::Bounds<gpui::Pixels>, gpui::Bounds<gpui::Pixels>) {
        (
            visual
                .debug_bounds("conversation-content")
                .expect("conversation content"),
            visual
                .debug_bounds("chat-dropzone")
                .expect("conversation column"),
        )
    }

    // Left list out, right pane closed: the icon and the panel both
    // show, and the summary's watch is the engine's one subscriber.
    visual.run_until_parked();
    pump(visual, &runtime);
    let sidebar = visual
        .debug_bounds("sidebar-new-chat")
        .expect("the chat list is out on the left");
    let (_, column) = content_and_column(visual);
    assert!(
        sidebar.right() <= column.left(),
        "the chat list stands beside the column: {sidebar:?} {column:?}"
    );
    assert_eq!(engine.subscribers(), 1, "the summary subscribed");
    assert!(visual.debug_bounds("chat-controls-trigger").is_some());
    assert!(
        visual.debug_bounds("chat-controls-panel").is_some(),
        "the panel shows with the left sidebar out"
    );

    // The right pane opens, by its own toggle: the icon and the panel
    // both leave, the content takes the column back, and the summary's
    // watch is gone on the engine's side.
    shell.update(visual, |shell, cx| shell.toggle_right_pane(cx));
    visual.run_until_parked();
    pump(visual, &runtime);
    let (content, column) = content_and_column(visual);
    assert!(
        visual.debug_bounds("chat-controls-trigger").is_none(),
        "no icon while the right pane is open"
    );
    assert!(visual.debug_bounds("chat-controls-panel").is_none());
    assert!(
        column.right() < px(1_799.0),
        "the docked pane keeps its share of the window: {column:?}"
    );
    assert!(
        near(width(content), width(column)),
        "the content owns the whole column again: {content:?} {column:?}"
    );
    assert_eq!(
        engine.subscribers(),
        0,
        "the summary's watch left with the panel"
    );
    shell.read_with(visual, |shell, cx| {
        assert!(shell.chat_controls_watch.is_none(), "no watch task");
        assert!(!shell.settings.sidebar_collapsed, "left sidebar still out");
        assert!(shell.right_pane_open(cx), "right pane out");
        assert!(!shell.right_pane_expanded, "not the takeover");
        assert!(
            shell.settings.state_card_expanded,
            "the avoidance never writes the preference"
        );
        assert!(!shell.chat_controls_panel_visible(shell.viewport_width, cx));
    });

    // Closing the right pane offers Chat Controls again.
    shell.update(visual, |shell, cx| shell.toggle_right_pane(cx));
    visual.run_until_parked();
    pump(visual, &runtime);
    let panel = visual
        .debug_bounds("chat-controls-panel")
        .expect("the panel returns once the right pane closes");
    let (content, column) = content_and_column(visual);
    assert!(visual.debug_bounds("chat-controls-trigger").is_some());
    assert!(
        content.right() <= panel.left(),
        "nothing lies under the panel"
    );
    assert!(
        panel.right() <= column.right(),
        "the panel stays inside the column: {panel:?} {column:?}"
    );
    assert!(
        content.size.width >= px(CHAT_PANEL_MIN),
        "the chat keeps its minimum: {:?}",
        content.size.width
    );
    assert_eq!(
        engine.subscribers(),
        1,
        "the summary re-arms once the panel shows again"
    );
    shell.read_with(visual, |shell, cx| {
        assert!(!shell.settings.sidebar_collapsed, "left sidebar still out");
        assert!(!shell.right_pane_open(cx), "right pane closed");
        assert!(shell.settings.state_card_expanded, "the preference stands");
        assert!(shell.chat_controls_panel_visible(shell.viewport_width, cx));
    });
}

#[gpui::test]
fn overflowing_todo_scrolls_only_its_list_while_changes_and_headers_stay_pinned(
    cx: &mut gpui::TestAppContext,
) {
    with_process_log_window(cx, |shell, state, engine, runtime, visual| {
        let todos: Vec<TodoCardItem> = (0..18)
            .map(|index| TodoCardItem {
                title: format!("Task {index}: {}", "long description ".repeat(4)),
                status: if index < 4 {
                    TodoItemStatus::Done
                } else if index == 4 {
                    TodoItemStatus::InProgress
                } else {
                    TodoItemStatus::Pending
                },
            })
            .collect();
        state.update(visual, |state, cx| {
            state.transcript = todo_transcript(todos);
            cx.notify();
        });
        engine.push_background_frame(vec![
            process_row("p1", "a", "sleep 10", None, true, None, 1_000),
            process_row("p2", "a", "sleep 20", None, true, None, 2_000),
        ]);
        pump(visual, runtime);

        // Expand Todo so all 18 rows render and exceed the 480px panel cap.
        let toggle = visual
            .debug_bounds("chat-controls-todo-toggle")
            .expect("Show all toggle");
        visual.simulate_click(toggle.center(), Default::default());
        pump(visual, runtime);

        let body = visual
            .debug_bounds("chat-controls-body")
            .expect("panel body");
        assert!(
            body.size.height <= px(PANEL_MAX_BODY_HEIGHT + 0.5),
            "panel stays capped: {body:?}"
        );
        let changes_before = visual
            .debug_bounds("chat-controls-changes-section")
            .expect("changes section");
        let bg_list_before = visual
            .debug_bounds("chat-controls-bg-list")
            .expect("background list");
        assert!(
            bg_list_before.size.height >= px(2.0 * BG_ROW_HEIGHT + BG_ROW_GAP - 0.5),
            "small 2-row Background list stays unclipped: {bg_list_before:?}"
        );
        let progress_before = visual
            .debug_bounds("chat-controls-todo-progress")
            .expect("todo header progress");
        let toggle_before = visual
            .debug_bounds("chat-controls-todo-toggle")
            .expect("todo toggle");
        let todo_list = visual
            .debug_bounds("chat-controls-todo-list")
            .expect("todo list");
        let row0_before = visual
            .debug_bounds("chat-controls-todo-row-0")
            .expect("first todo row");

        visual.simulate_event(gpui::ScrollEvent {
            position: todo_list.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.0), px(-120.0))),
            ..Default::default()
        });
        visual.run_until_parked();

        let row0_after = visual
            .debug_bounds("chat-controls-todo-row-0")
            .expect("first todo row after scroll");
        assert!(
            row0_after.top() < row0_before.top(),
            "todo rows scrolled upward: before={row0_before:?} after={row0_after:?}"
        );
        let offset_y = shell.read_with(visual, |shell, _| {
            shell.chat_controls_todo_scroll.offset().y
        });
        assert!(offset_y < px(0.0), "todo scroll handle moved: {offset_y:?}");

        assert_eq!(
            visual.debug_bounds("chat-controls-changes-section"),
            Some(changes_before),
            "Changes stays pinned at the top"
        );
        assert_eq!(
            visual.debug_bounds("chat-controls-bg-list"),
            Some(bg_list_before),
            "Background stays pinned and unclipped"
        );
        assert_eq!(
            visual.debug_bounds("chat-controls-todo-progress"),
            Some(progress_before),
            "Todo header stays pinned"
        );
        assert_eq!(
            visual.debug_bounds("chat-controls-todo-toggle"),
            Some(toggle_before),
            "Show fewer toggle stays pinned"
        );
    });
}

#[gpui::test]
fn overflowing_background_scrolls_only_its_list(cx: &mut gpui::TestAppContext) {
    with_process_log_window(cx, |shell, state, engine, runtime, visual| {
        let todos: Vec<TodoCardItem> = (0..2)
            .map(|index| TodoCardItem {
                title: format!("Short task {index}"),
                status: TodoItemStatus::Pending,
            })
            .collect();
        state.update(visual, |state, cx| {
            state.transcript = todo_transcript(todos);
            cx.notify();
        });
        let bg_rows: Vec<serde_json::Value> = (0..20)
            .map(|index| {
                process_row(
                    &format!("p{index}"),
                    "a",
                    &format!("cmd {index}"),
                    None,
                    true,
                    None,
                    1_000 + index as u64,
                )
            })
            .collect();
        engine.push_background_frame(bg_rows);
        pump(visual, runtime);

        let body = visual
            .debug_bounds("chat-controls-body")
            .expect("panel body");
        assert!(
            body.size.height <= px(PANEL_MAX_BODY_HEIGHT + 0.5),
            "panel stays capped: {body:?}"
        );
        let changes_before = visual
            .debug_bounds("chat-controls-changes-section")
            .expect("changes section");
        let todo_list_before = visual
            .debug_bounds("chat-controls-todo-list")
            .expect("todo list");
        assert!(
            todo_list_before.size.height >= px(2.0 * TODO_ROW_MIN_HEIGHT - 0.5),
            "small 2-row Todo list stays unclipped: {todo_list_before:?}"
        );
        let bg_list = visual
            .debug_bounds("chat-controls-bg-list")
            .expect("background list");
        let bg_row0_before = visual
            .debug_bounds("chat-controls-bg-row-p0")
            .expect("first background row");

        visual.simulate_event(gpui::ScrollEvent {
            position: bg_list.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.0), px(-120.0))),
            ..Default::default()
        });
        visual.run_until_parked();

        let bg_row0_after = visual
            .debug_bounds("chat-controls-bg-row-p0")
            .expect("first background row after scroll");
        assert!(
            bg_row0_after.top() < bg_row0_before.top(),
            "background rows scrolled upward: before={bg_row0_before:?} after={bg_row0_after:?}"
        );
        let offset_y = shell.read_with(visual, |shell, _| shell.chat_controls_bg_scroll.offset().y);
        assert!(
            offset_y < px(0.0),
            "background scroll handle moved: {offset_y:?}"
        );

        assert_eq!(
            visual.debug_bounds("chat-controls-changes-section"),
            Some(changes_before),
            "Changes stays pinned at the top"
        );
        assert_eq!(
            visual.debug_bounds("chat-controls-todo-list"),
            Some(todo_list_before),
            "Todo stays pinned and unclipped"
        );
    });
}
