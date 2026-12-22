//! Background section tests: the rows and their Stop / Remove actions
//! over the standing `WatchBackgroundProcesses` watch, the armed two-click
//! workflow stop, and the process row's log tab.

use std::sync::Arc;

use super::*;
use crate::shell::chat_controls::tests::common::{
    BackgroundEngine, attach_background_engine, bg_selector, make_changes_shell, mount, plain_chat,
    process_row, pump, with_process_log_window, workflow_row,
};
use crate::shell::right_pane::RightSurface;

// ---- Rows, actions and the standing watch ----

fn row_fixture(value: serde_json::Value) -> BackgroundProcessStatus {
    serde_json::from_value(value).expect("background row fixture")
}

fn bg_state_mark(id: &str, shape: &str) -> &'static str {
    Box::leak(format!("chat-controls-bg-state-{id}-{shape}").into_boxed_str())
}

#[gpui::test]
fn chat_controls_background_lists_rows_and_stop_remove_use_real_rpcs(
    cx: &mut gpui::TestAppContext,
) {
    let _locale = crate::i18n::tests::locale_lock();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let engine = Arc::new(BackgroundEngine::default());
    let (shell, state) = make_changes_shell(
        cx,
        vec![plain_chat("c1"), plain_chat("c2")],
        Vec::new(),
        true,
    );
    attach_background_engine(&state, engine.clone(), &runtime, cx);
    let visual = mount(&shell, cx);
    pump(visual, &runtime);
    assert_eq!(engine.subscribers(), 1, "the standing watch subscribed");

    // One snapshot frame for chat c1: a live workflow, a running
    // process, an exited one (engine order: started_at ascending).
    engine.push_background_frame(vec![
        workflow_row("w1", "c1", "research sweep", 3, 3400, 1_000),
        process_row("p1", "c1", "sleep 30", Some(4321), true, None, 2_000),
        process_row("p2", "c1", "sleep 5", Some(505), false, Some(3), 3_000),
    ]);
    pump(visual, &runtime);
    assert!(
        visual
            .debug_bounds("chat-controls-background-section")
            .is_some(),
        "the section renders for the selected chat's rows"
    );
    for id in ["w1", "p1", "p2"] {
        assert!(
            visual.debug_bounds(bg_selector("act", id)).is_some(),
            "row {id} renders"
        );
    }
    // The exited row removes itself: the frame's exit sent one
    // RemoveBackgroundProcess for it — nothing for the running row or
    // the workflow — and the row itself stays until the engine's frame
    // says otherwise (no local removal).
    let actions = engine.actions();
    assert_eq!(actions.len(), 1, "the exit frame sent one remove");
    assert_eq!(actions[0].0, methods::REMOVE_BACKGROUND_PROCESS);
    assert_eq!(actions[0].1, serde_json::json!({ "processId": "p2" }));
    assert!(
        visual.debug_bounds("chat-controls-bg-act-p2").is_some(),
        "the engine has not yet answered: the row is still on screen"
    );

    // An empty-list chat hides the whole section — no placeholder.
    state.update(visual, |state, cx| state.select_chat(Some("c2".into()), cx));
    pump(visual, &runtime);
    assert!(
        visual
            .debug_bounds("chat-controls-background-section")
            .is_none(),
        "no rows, no section"
    );
    state.update(visual, |state, cx| state.select_chat(Some("c1".into()), cx));
    pump(visual, &runtime);

    // A running process's only action is Stop = KillBackgroundProcess,
    // and the row survives it: the list only moves when the next watch
    // frame says so.
    let stop = visual
        .debug_bounds("chat-controls-bg-act-p1")
        .expect("the running row's Stop");
    visual.simulate_click(stop.center(), Default::default());
    pump(visual, &runtime);
    let kill = engine
        .actions()
        .into_iter()
        .find(|(method, _)| method == methods::KILL_BACKGROUND_PROCESS)
        .expect("the click sent KillBackgroundProcess");
    assert_eq!(kill.1, serde_json::json!({ "processId": "p1" }));
    assert!(
        visual.debug_bounds("chat-controls-bg-act-p1").is_some(),
        "a kill never removes the row locally"
    );
    state.read_with(visual, |state, _| {
        assert_eq!(state.background_processes.len(), 3, "all rows intact");
        let row = state
            .background_processes
            .iter()
            .find(|row| row.process_id == "p1")
            .expect("the killed row stays listed");
        assert!(row.running, "no local fake exit either");
    });

    // An exited process's × is the hand-rolled retry of that remove,
    // with the real params.
    engine.clear_calls();
    let remove = visual
        .debug_bounds("chat-controls-bg-act-p2")
        .expect("the exited row's Remove");
    visual.simulate_click(remove.center(), Default::default());
    pump(visual, &runtime);
    let actions = engine.actions();
    assert_eq!(actions.len(), 1, "only the remove was sent");
    assert_eq!(actions[0].0, methods::REMOVE_BACKGROUND_PROCESS);
    assert_eq!(actions[0].1, serde_json::json!({ "processId": "p2" }));

    // The workflow row never rides kill/remove, and the killed row is
    // never removed behind the user's back.
    let traffic = engine.recorded();
    assert!(
        !traffic.iter().any(|(method, params)| {
            (method == methods::KILL_BACKGROUND_PROCESS
                || method == methods::REMOVE_BACKGROUND_PROCESS)
                && params["processId"] == "w1"
        }),
        "a workflow row never becomes kill/remove traffic"
    );
    assert!(
        !traffic.iter().any(|(method, params)| {
            method == methods::REMOVE_BACKGROUND_PROCESS && params["processId"] == "p1"
        }),
        "the killed row was never removed"
    );
}

#[gpui::test]
fn chat_controls_background_failed_actions_keep_real_state_and_allow_retry(
    cx: &mut gpui::TestAppContext,
) {
    let _locale = crate::i18n::tests::locale_lock();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let engine = Arc::new(BackgroundEngine::default());
    let (shell, state) = make_changes_shell(cx, vec![plain_chat("c1")], Vec::new(), true);
    attach_background_engine(&state, engine.clone(), &runtime, cx);
    let visual = mount(&shell, cx);
    pump(visual, &runtime);
    // Every action fails, the way an unreachable engine would — set
    // before the frame, so the exited row's own remove is refused too.
    engine.set_fail_actions(true);
    engine.push_background_frame(vec![
        workflow_row("w1", "c1", "long haul", 2, 0, 1_000),
        process_row("p1", "c1", "sleep 30", Some(4321), true, None, 2_000),
        process_row("p2", "c1", "sleep 5", Some(505), false, Some(3), 3_000),
    ]);
    pump(visual, &runtime);
    assert_eq!(
        engine.failed(),
        [methods::REMOVE_BACKGROUND_PROCESS],
        "the exit frame's own remove was refused"
    );
    assert!(
        visual.debug_bounds("chat-controls-bg-act-p2").is_some(),
        "a refused automatic remove leaves the row listed"
    );
    engine.clear_calls();

    // A failed kill keeps the row exactly as it was: still listed,
    // still running — no local fake exit, no local removal.
    let stop = visual
        .debug_bounds("chat-controls-bg-act-p1")
        .expect("the running row's Stop");
    visual.simulate_click(stop.center(), Default::default());
    pump(visual, &runtime);
    let actions = engine.actions();
    assert_eq!(actions.len(), 1, "only the kill was sent");
    assert_eq!(actions[0].0, methods::KILL_BACKGROUND_PROCESS);
    assert_eq!(actions[0].1, serde_json::json!({ "processId": "p1" }));
    assert!(
        visual.debug_bounds("chat-controls-bg-act-p1").is_some(),
        "the row survives a failed kill"
    );
    state.read_with(visual, |state, _| {
        let row = state
            .background_processes
            .iter()
            .find(|row| row.process_id == "p1")
            .expect("the row is still listed");
        assert!(row.running, "no local fake exit");
        assert_eq!(row.exit_code, None, "no fabricated exit code either");
    });

    // The × retries that refused remove by hand; refused again, the
    // exited row stays listed for the next try.
    let remove = visual
        .debug_bounds("chat-controls-bg-act-p2")
        .expect("the exited row's Remove");
    visual.simulate_click(remove.center(), Default::default());
    pump(visual, &runtime);
    let actions = engine.actions();
    assert_eq!(actions.len(), 2, "the remove was also sent");
    assert_eq!(actions[1].0, methods::REMOVE_BACKGROUND_PROCESS);
    assert_eq!(actions[1].1, serde_json::json!({ "processId": "p2" }));
    assert!(
        visual.debug_bounds("chat-controls-bg-act-p2").is_some(),
        "the exited row survives a refused remove"
    );
    state.read_with(visual, |state, _| {
        assert!(
            state
                .background_processes
                .iter()
                .any(|row| row.process_id == "p2"),
            "no local removal on failure"
        );
    });

    // The failed kill's button still works: a second press issues the
    // call again — failure never disabled it (retry allowed).
    let stop = visual
        .debug_bounds("chat-controls-bg-act-p1")
        .expect("the button remains after the failure");
    visual.simulate_click(stop.center(), Default::default());
    pump(visual, &runtime);
    assert_eq!(
        engine
            .actions()
            .iter()
            .filter(|(method, _)| method == methods::KILL_BACKGROUND_PROCESS)
            .count(),
        2,
        "the failed kill is retryable"
    );
    // The seam was live the whole time: every remove — the frame's own
    // and the hand one — and both kills actually drew errors from the
    // engine, so the preserved rows above are the failure branch's
    // doing, not a stub that quietly succeeded.
    assert_eq!(
        engine.failed(),
        [
            methods::REMOVE_BACKGROUND_PROCESS,
            methods::KILL_BACKGROUND_PROCESS,
            methods::REMOVE_BACKGROUND_PROCESS,
            methods::KILL_BACKGROUND_PROCESS
        ]
    );
    // None of this touched the workflow's stop.
    assert!(
        engine
            .actions()
            .iter()
            .all(|(method, _)| method != methods::STOP_WORKFLOW),
        "the failure phase sent no workflow stop"
    );
}

/// The exited row's self-removal as a transition out of the running
/// state, and again as an opening snapshot: a running row sends
/// nothing; its exit frame sends one `RemoveBackgroundProcess`; the
/// engine's frame without the row takes it off screen; and a frame that
/// still carries an exited row (a resubscribe's snapshot after a
/// refused remove) tries again rather than adopting the row.
#[gpui::test]
fn chat_controls_background_exited_rows_remove_themselves(cx: &mut gpui::TestAppContext) {
    let _locale = crate::i18n::tests::locale_lock();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let engine = Arc::new(BackgroundEngine::default());
    let (shell, state) = make_changes_shell(cx, vec![plain_chat("c1")], Vec::new(), true);
    attach_background_engine(&state, engine.clone(), &runtime, cx);
    let visual = mount(&shell, cx);
    pump(visual, &runtime);

    // Running: the frame sends nothing.
    engine.push_background_frame(vec![
        workflow_row("w1", "c1", "research sweep", 3, 3400, 1_000),
        process_row("p1", "c1", "sleep 30", Some(4321), true, None, 2_000),
    ]);
    pump(visual, &runtime);
    assert!(engine.actions().is_empty(), "a running row removes nothing");

    // Exit: one remove, for the exited row alone — the workflow row and
    // a running one never become remove traffic.
    engine.push_background_frame(vec![
        workflow_row("w1", "c1", "research sweep", 3, 3400, 1_000),
        process_row("p1", "c1", "sleep 30", Some(4321), false, Some(0), 2_000),
        process_row("p2", "c1", "sleep 9", Some(9), true, None, 2_100),
    ]);
    pump(visual, &runtime);
    let actions = engine.actions();
    assert_eq!(actions.len(), 1, "the exit frame sent exactly one remove");
    assert_eq!(actions[0].0, methods::REMOVE_BACKGROUND_PROCESS);
    assert_eq!(actions[0].1, serde_json::json!({ "processId": "p1" }));
    assert!(
        visual.debug_bounds("chat-controls-bg-act-p1").is_some(),
        "the row stays until the engine's frame takes it"
    );

    // The engine's own bump: its frame without the row takes it off
    // screen, and an exited-free frame sends nothing further.
    engine.clear_calls();
    engine.push_background_frame(vec![
        workflow_row("w1", "c1", "research sweep", 3, 3400, 1_000),
        process_row("p2", "c1", "sleep 9", Some(9), true, None, 2_100),
    ]);
    pump(visual, &runtime);
    assert!(
        visual.debug_bounds("chat-controls-bg-act-p1").is_none(),
        "the removed row is gone"
    );
    assert!(
        visual.debug_bounds("chat-controls-bg-act-p2").is_some(),
        "the running row is untouched"
    );
    assert!(engine.actions().is_empty(), "nothing exited, nothing sent");

    // A snapshot that still carries an exited row — a resubscribe after
    // a refused remove — removes it too, rather than adopting the row.
    engine.push_background_frame(vec![process_row(
        "p1",
        "c1",
        "sleep 30",
        Some(4321),
        false,
        Some(0),
        2_000,
    )]);
    pump(visual, &runtime);
    let actions = engine.actions();
    assert_eq!(actions.len(), 1, "the snapshot's exited row is removed too");
    assert_eq!(actions[0].0, methods::REMOVE_BACKGROUND_PROCESS);
    assert_eq!(actions[0].1, serde_json::json!({ "processId": "p1" }));
}

#[gpui::test]
fn chat_controls_background_close_panel_keeps_work_watch_and_rows(cx: &mut gpui::TestAppContext) {
    let _locale = crate::i18n::tests::locale_lock();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let engine = Arc::new(BackgroundEngine::default());
    let (shell, state) = make_changes_shell(cx, vec![plain_chat("c1")], Vec::new(), true);
    attach_background_engine(&state, engine.clone(), &runtime, cx);
    let visual = mount(&shell, cx);
    pump(visual, &runtime);
    engine.push_background_frame(vec![
        workflow_row("w1", "c1", "long haul", 4, 12_000, 1_000),
        process_row("p1", "c1", "sleep 30", Some(99), true, None, 2_000),
    ]);
    pump(visual, &runtime);
    assert!(
        visual
            .debug_bounds("chat-controls-background-section")
            .is_some()
    );

    engine.clear_calls();
    let trigger = visual
        .debug_bounds("chat-controls-trigger")
        .expect("the Titlebar trigger");
    visual.simulate_click(trigger.center(), Default::default());
    pump(visual, &runtime);
    assert!(
        visual.debug_bounds("chat-controls-panel").is_none(),
        "the panel closed"
    );
    assert!(
        engine.recorded().is_empty(),
        "closing sent no RPC at all — no kill, remove, stop, or watch traffic"
    );
    assert_eq!(
        engine.subscribers(),
        1,
        "the standing watch neither stopped nor resubscribed"
    );
    state.read_with(visual, |state, _| {
        assert_eq!(state.background_processes.len(), 2, "the frame is intact");
        assert!(
            state.background_processes.iter().all(|row| row.running),
            "no row was stopped, removed, or hidden"
        );
    });
    // Best-effort only: the old titlebar surfaces never carried debug
    // selectors, so bounds cannot find them by construction — the
    // binding proof of their absence is the deleted render path with
    // zero remaining references, automated by
    // `old_background_popup_has_no_render_path_references` below.
    assert!(visual.debug_bounds("background-processes").is_none());
    assert!(visual.debug_bounds("background-menu-card").is_none());

    // Reopening shows the same rows, still with no running count.
    let trigger = visual
        .debug_bounds("chat-controls-trigger")
        .expect("the trigger reopens the panel");
    visual.simulate_click(trigger.center(), Default::default());
    pump(visual, &runtime);
    assert!(
        visual
            .debug_bounds("chat-controls-background-section")
            .is_some()
    );
    for id in ["w1", "p1"] {
        assert!(
            visual.debug_bounds(bg_selector("act", id)).is_some(),
            "row {id} renders as it did"
        );
    }
    assert!(
        visual
            .debug_bounds("chat-controls-background-count")
            .is_none(),
        "the running count is gone"
    );
    assert_eq!(engine.subscribers(), 1, "no resubscription on reopen");
}

/// A removal guard, automated. The old Titlebar
/// Background icon and popup carried no debug selectors, so the
/// `debug_bounds` checks in
/// `chat_controls_background_close_panel_keeps_work_watch_and_rows`
/// cannot find them by construction — the binding proof is structural.
/// `include_str!` freezes the two render-path files that hosted the old
/// surfaces (`shell.rs` owned the popup state, `tabs.rs` the icon and
/// card) into the test binary: reintroducing any of the popup's names
/// fails this test instead of waiting for review to grep by hand.
#[test]
fn old_background_popup_has_no_render_path_references() {
    for (name, source) in [
        ("shell.rs", include_str!("../../../shell.rs")),
        ("tabs.rs", include_str!("../../tabs.rs")),
    ] {
        for banned in [
            "background_menu",
            "render_background_menu",
            "background-processes",
            "background-menu-card",
        ] {
            assert!(
                !source.contains(banned),
                "{name} mentions {banned} — the old Titlebar Background popup is back"
            );
        }
    }
}

#[gpui::test]
fn chat_controls_background_chat_switch_shows_only_new_chat_rows(cx: &mut gpui::TestAppContext) {
    let _locale = crate::i18n::tests::locale_lock();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let engine = Arc::new(BackgroundEngine::default());
    let (shell, state) = make_changes_shell(
        cx,
        vec![plain_chat("c1"), plain_chat("c2")],
        Vec::new(),
        true,
    );
    attach_background_engine(&state, engine.clone(), &runtime, cx);
    let visual = mount(&shell, cx);
    pump(visual, &runtime);
    // One global snapshot: both chats' rows interleaved the way the
    // engine's merged list carries them.
    engine.push_background_frame(vec![
        process_row("p1", "c1", "sleep 30", Some(1), true, None, 1_000),
        workflow_row("w1", "c1", "c1 run", 1, 0, 2_000),
        process_row("p2", "c2", "sleep 9", Some(2), true, None, 3_000),
        workflow_row("w2", "c2", "c2 run", 1, 0, 4_000),
    ]);
    pump(visual, &runtime);
    for id in ["p1", "w1"] {
        assert!(
            visual.debug_bounds(bg_selector("act", id)).is_some(),
            "c1's row {id} renders while c1 is selected"
        );
    }
    for id in ["p2", "w2"] {
        assert!(
            visual.debug_bounds(bg_selector("act", id)).is_none(),
            "c2's row {id} is absent while c1 is selected"
        );
    }

    // The switch re-reads the same standing frames — no residue, no new
    // request.
    state.update(visual, |state, cx| state.select_chat(Some("c2".into()), cx));
    pump(visual, &runtime);
    for id in ["p2", "w2"] {
        assert!(
            visual.debug_bounds(bg_selector("act", id)).is_some(),
            "c2's row {id} renders after the switch"
        );
    }
    for id in ["p1", "w1"] {
        assert!(
            visual.debug_bounds(bg_selector("act", id)).is_none(),
            "c1's row {id} left no residue"
        );
    }
    assert_eq!(
        engine.subscribers(),
        1,
        "the switch added no subscription or poll"
    );
    assert!(
        engine.actions().is_empty(),
        "the switch sent no business RPC"
    );
    assert_eq!(
        engine
            .recorded()
            .iter()
            .filter(|(method, _)| method == methods::WATCH_BACKGROUND_PROCESSES)
            .count(),
        1,
        "no background request beyond the one standing watch"
    );
}

#[gpui::test]
fn chat_controls_background_row_labels_and_order_match_existing_semantics(
    cx: &mut gpui::TestAppContext,
) {
    let _locale = crate::i18n::tests::locale_lock();
    let now = 10_000_000;
    // A workflow with tokens: the progress line, and nothing else.
    let run = row_fixture(workflow_row("w1", "c1", "sweep", 3, 3400, now - 200_000));
    let label = background_meta(&run).expect("a workflow row carries its progress");
    assert!(label.contains("3 agents"), "agents in the label: {label}");
    assert!(label.contains("3.4k"), "compact tokens: {label}");
    // Without (or with zero) tokens, the agents-only form.
    let plain_run = row_fixture(workflow_row("w2", "c1", "gather", 4, 0, now));
    let label = background_meta(&plain_run).expect("workflow label");
    assert!(label.contains("4 agents"), "label: {label}");
    assert!(!label.contains('·'), "no token slot: {label}");
    // A process row has no progress line. A frame without `name` shows
    // the command.
    let running = row_fixture(process_row(
        "p1",
        "c1",
        "sleep 30",
        Some(4321),
        true,
        None,
        now - 1_000,
    ));
    assert!(background_meta(&running).is_none());
    let mut unnamed = process_row("p1", "c1", "sleep 30", Some(4321), true, None, now - 1_000);
    unnamed.as_object_mut().unwrap().remove("name");
    let unnamed = row_fixture(unnamed);
    assert_eq!(background_task_name(&unnamed), "sleep 30");
    let theme = Theme::light();
    let clean_exit = row_fixture(process_row(
        "p3",
        "c1",
        "true",
        Some(2),
        false,
        Some(0),
        now,
    ));
    let failed = row_fixture(process_row(
        "p2",
        "c1",
        "sleep 5",
        Some(9),
        false,
        Some(3),
        now,
    ));
    assert_eq!(exited_dot_color(&clean_exit, &theme), theme.text_faint);
    assert_eq!(exited_dot_color(&failed, &theme), theme.danger);

    // The rows render in the frame's order — the engine merges and
    // sorts (`started_at` then id); the UI passes that order through.
    // The frame here is deliberately scrambled.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let engine = Arc::new(BackgroundEngine::default());
    let (shell, state) = make_changes_shell(cx, vec![plain_chat("c1")], Vec::new(), true);
    attach_background_engine(&state, engine.clone(), &runtime, cx);
    let visual = mount(&shell, cx);
    pump(visual, &runtime);
    engine.push_background_frame(vec![
        process_row("third", "c1", "sleep 3", Some(3), true, None, 3_000),
        process_row("first", "c1", "sleep 1", Some(1), true, None, 1_000),
        process_row("second", "c1", "sleep 2", Some(2), true, None, 2_000),
    ]);
    pump(visual, &runtime);
    let y_of = |visual: &mut gpui::VisualTestContext, id: &str| {
        visual
            .debug_bounds(bg_selector("name", id))
            .unwrap_or_else(|| panic!("row {id}'s name renders"))
            .origin
            .y
    };
    let top = y_of(visual, "third");
    let middle = y_of(visual, "first");
    let bottom = y_of(visual, "second");
    assert!(
        top < middle && middle < bottom,
        "the frame's order is the render order: {top} < {middle} < {bottom}"
    );
    for id in ["third", "first", "second"] {
        assert!(
            visual.debug_bounds(bg_state_mark(id, "ring")).is_some(),
            "{id} is running, so it draws the ring"
        );
        assert!(visual.debug_bounds(bg_state_mark(id, "dot")).is_none());
        assert!(
            visual.debug_bounds(bg_selector("cmd", id)).is_none(),
            "{id} has no command line"
        );
    }
    engine.push_background_frame(vec![
        process_row("ok", "c1", "true", Some(2), false, Some(0), 1_000),
        process_row("bad", "c1", "false", Some(9), false, Some(3), 2_000),
    ]);
    pump(visual, &runtime);
    for id in ["ok", "bad"] {
        assert!(
            visual.debug_bounds(bg_state_mark(id, "dot")).is_some(),
            "{id} has exited, so it draws a dot"
        );
        assert!(visual.debug_bounds(bg_state_mark(id, "ring")).is_none());
        assert!(visual.debug_bounds(bg_selector("cmd", id)).is_none());
    }
}

#[gpui::test]
fn chat_controls_background_long_name_stays_inside_the_panel(cx: &mut gpui::TestAppContext) {
    let _locale = crate::i18n::tests::locale_lock();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let engine = Arc::new(BackgroundEngine::default());
    let (shell, state) = make_changes_shell(cx, vec![plain_chat("bg-chat")], Vec::new(), true);
    attach_background_engine(&state, engine.clone(), &runtime, cx);
    let visual = mount(&shell, cx);
    pump(visual, &runtime);
    // A task name far past any sane width (it must not break the panel
    // open, and the row stays one line).
    let mut row = process_row("long", "bg-chat", "npm run dev", Some(7), true, None, 1_000);
    row["name"] = serde_json::Value::String("n".repeat(120));
    engine.push_background_frame(vec![row]);
    pump(visual, &runtime);
    let panel = visual
        .debug_bounds("chat-controls-panel")
        .expect("the panel renders");
    assert!(
        panel.size.width <= px(PANEL_WIDTH),
        "the panel stays at its max width: {:?}",
        panel.size.width
    );
    let name = visual
        .debug_bounds("chat-controls-bg-name-long")
        .expect("the task name renders (truncated, full command on hover)");
    assert!(
        name.origin.x >= panel.origin.x
            && name.origin.x + name.size.width <= panel.origin.x + panel.size.width,
        "the name stays inside the panel: name {:?} panel {:?}",
        name,
        panel
    );
    let row = visual
        .debug_bounds("chat-controls-bg-row-long")
        .expect("the row renders");
    assert!(
        (f32::from(row.size.height) - 28.0).abs() < 1.0,
        "the row stays a single line: {:?}",
        row.size.height
    );
    assert!(
        visual.debug_bounds("chat-controls-bg-act-long").is_some(),
        "the running row's Stop renders beside it"
    );
}

// ---- Armed workflow stop ----

/// The armed run's `(chat_id, call_id)`.
fn armed_run(shell: &Shell) -> Option<(&str, &str)> {
    shell
        .workflow_stop_arm
        .as_ref()
        .map(|arm| (arm.chat_id.as_str(), arm.call_id.as_str()))
}

#[gpui::test]
fn chat_controls_background_workflow_stop_arms_confirms_and_routes_stopworkflow(
    cx: &mut gpui::TestAppContext,
) {
    let _locale = crate::i18n::tests::locale_lock();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let engine = Arc::new(BackgroundEngine::default());
    let (shell, state) = make_changes_shell(cx, vec![plain_chat("c1")], Vec::new(), true);
    attach_background_engine(&state, engine.clone(), &runtime, cx);
    let visual = mount(&shell, cx);
    pump(visual, &runtime);
    engine.push_background_frame(vec![workflow_row(
        "w1",
        "c1",
        "gather sources",
        2,
        0,
        1_000,
    )]);
    pump(visual, &runtime);
    engine.clear_calls();
    let armed_row = |visual: &mut gpui::VisualTestContext| {
        visual
            .debug_bounds("chat-controls-bg-act-w1")
            .expect("the workflow row's Stop")
    };

    // First press: arm, send nothing.
    let row = armed_row(visual);
    visual.simulate_click(row.center(), Default::default());
    visual.run_until_parked();
    assert!(engine.actions().is_empty(), "the arm press sends nothing");
    shell.read_with(visual, |shell, _| {
        assert_eq!(
            armed_run(shell),
            Some(("c1", "w1")),
            "the arm is set inside the window"
        );
    });

    // Second press inside the window: StopWorkflow with the real ids,
    // and the arm retires.
    let row = armed_row(visual);
    visual.simulate_click(row.center(), Default::default());
    pump(visual, &runtime);
    let actions = engine.actions();
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].0, methods::STOP_WORKFLOW);
    assert_eq!(
        actions[0].1,
        serde_json::json!({ "chatId": "c1", "callId": "w1" })
    );
    shell.read_with(visual, |shell, _| {
        assert!(shell.workflow_stop_arm.is_none(), "the arm retired");
    });

    // Past the window the timer retires its own arm, and a single press
    // re-arms instead of stopping. Forget the first stop so only this
    // phase's traffic counts.
    engine.clear_calls();
    let row = armed_row(visual);
    visual.simulate_click(row.center(), Default::default());
    visual.run_until_parked();
    shell.read_with(visual, |shell, _| {
        assert!(shell.workflow_stop_arm.is_some(), "re-armed");
    });
    visual
        .executor()
        .advance_clock(Duration::from_millis(Shell::WORKFLOW_STOP_ARM_MS));
    visual.run_until_parked();
    shell.read_with(visual, |shell, _| {
        assert!(
            shell.workflow_stop_arm.is_none(),
            "the arm lapses at the window"
        );
    });
    let row = armed_row(visual);
    visual.simulate_click(row.center(), Default::default());
    visual.run_until_parked();
    shell.read_with(visual, |shell, _| {
        assert!(shell.workflow_stop_arm.is_some(), "a fresh arm, no RPC");
    });
    assert!(engine.actions().is_empty(), "still nothing sent");

    // …and the second press completes with StopWorkflow. The kill
    // surface was never touched by any of this.
    let row = armed_row(visual);
    visual.simulate_click(row.center(), Default::default());
    pump(visual, &runtime);
    assert_eq!(
        engine.actions().len(),
        1,
        "the lapsed arm's second cycle stops on the confirm press"
    );
    assert!(
        engine
            .recorded()
            .iter()
            .all(|(method, _)| method != methods::KILL_BACKGROUND_PROCESS),
        "a workflow never reaches the kill surface"
    );
}

#[gpui::test]
fn chat_controls_background_arm_never_crosses_chats_or_dead_rows(cx: &mut gpui::TestAppContext) {
    let _locale = crate::i18n::tests::locale_lock();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let engine = Arc::new(BackgroundEngine::default());
    let (shell, state) = make_changes_shell(
        cx,
        vec![plain_chat("c1"), plain_chat("c2")],
        Vec::new(),
        true,
    );
    attach_background_engine(&state, engine.clone(), &runtime, cx);
    let visual = mount(&shell, cx);
    pump(visual, &runtime);
    // Two chats each holding a run with the SAME call id — legal on the
    // engine, which keys runs by (chat_id, call_id). Only the selected
    // chat's row is on screen at a time.
    engine.push_background_frame(vec![
        workflow_row("call-7", "c1", "first run", 1, 0, 1_000),
        workflow_row("call-7", "c2", "second run", 1, 0, 2_000),
    ]);
    pump(visual, &runtime);
    let armed_row = |visual: &mut gpui::VisualTestContext| {
        visual
            .debug_bounds("chat-controls-bg-act-call-7")
            .expect("the selected chat's call-7 row")
    };

    // Arm on c1.
    let row = armed_row(visual);
    visual.simulate_click(row.center(), Default::default());
    visual.run_until_parked();
    shell.read_with(visual, |shell, _| {
        assert_eq!(armed_run(shell), Some(("c1", "call-7")));
    });

    // Switch to c2: its same-named row must not be armed — if the arm
    // had carried by call id alone, this single press would be the
    // confirm and fire c2's run's stop.
    state.update(visual, |state, cx| state.select_chat(Some("c2".into()), cx));
    pump(visual, &runtime);
    assert!(
        engine.actions().is_empty(),
        "the chat switch itself sent nothing"
    );
    let row = armed_row(visual);
    visual.simulate_click(row.center(), Default::default());
    visual.run_until_parked();
    assert!(
        engine.actions().is_empty(),
        "the old chat's arm never confirmed on the new chat's row"
    );
    shell.read_with(visual, |shell, _| {
        assert_eq!(
            armed_run(shell),
            Some(("c2", "call-7")),
            "the press armed the NEW chat's row afresh"
        );
    });

    // Back to c1: the render-time cleanup retired the cross-chat arm,
    // so press one re-arms and press two stops with c1's chatId.
    state.update(visual, |state, cx| state.select_chat(Some("c1".into()), cx));
    pump(visual, &runtime);
    shell.read_with(visual, |shell, _| {
        assert!(
            shell.workflow_stop_arm.is_none(),
            "the switch cleared the other chat's arm"
        );
    });
    let row = armed_row(visual);
    visual.simulate_click(row.center(), Default::default());
    visual.run_until_parked();
    assert!(engine.actions().is_empty(), "press one only re-armed");
    let row = armed_row(visual);
    visual.simulate_click(row.center(), Default::default());
    pump(visual, &runtime);
    let actions = engine.actions();
    assert_eq!(actions.len(), 1);
    assert_eq!(
        actions[0].1,
        serde_json::json!({ "chatId": "c1", "callId": "call-7" }),
        "the confirm carries the armed chat's id"
    );

    // A settled run leaves the list; its arm has nothing left to act
    // on, and a NEW row never inherits the arm — a single press on it
    // must not confirm.
    engine.clear_calls();
    engine.push_background_frame(vec![workflow_row(
        "fresh-run",
        "c1",
        "replacement run",
        1,
        0,
        3_000,
    )]);
    pump(visual, &runtime);
    assert!(
        visual.debug_bounds("chat-controls-bg-act-call-7").is_none(),
        "the settled run's row left the list"
    );
    let fresh = visual
        .debug_bounds("chat-controls-bg-act-fresh-run")
        .expect("the replacement row renders");
    visual.simulate_click(fresh.center(), Default::default());
    visual.run_until_parked();
    assert!(
        engine.actions().is_empty(),
        "the dead run's arm did not turn the new row's press into a confirm"
    );
    shell.read_with(visual, |shell, _| {
        assert_eq!(
            armed_run(shell),
            Some(("c1", "fresh-run")),
            "the new row armed itself, nothing inherited"
        );
    });

    // A replacement run that REUSES the armed call id — a provider may
    // repeat ids inside one chat — is still a different run: its row
    // starts unarmed, so one press arms it instead of confirming the
    // stop the previous run's first click asked for.
    engine.clear_calls();
    engine.push_background_frame(vec![workflow_row(
        "fresh-run",
        "c1",
        "replacement reusing the id",
        1,
        0,
        4_000,
    )]);
    pump(visual, &runtime);
    let reused = visual
        .debug_bounds("chat-controls-bg-act-fresh-run")
        .expect("the same-id replacement renders");
    visual.simulate_click(reused.center(), Default::default());
    visual.run_until_parked();
    assert!(
        engine.actions().is_empty(),
        "the earlier run's arm did not turn the replacement's press into a confirm"
    );
    shell.read_with(visual, |shell, _| {
        assert_eq!(
            armed_run(shell),
            Some(("c1", "fresh-run")),
            "armed afresh for the replacement run"
        );
    });
    visual
        .executor()
        .advance_clock(Duration::from_millis(Shell::WORKFLOW_STOP_ARM_MS));
    visual.run_until_parked();
    shell.read_with(visual, |shell, _| {
        assert!(shell.workflow_stop_arm.is_none(), "the arm lapses");
    });
}

/// Two live workflow runs of the SAME chat list together — the oldest
/// first — each with its own row and its own stop, and the running count
/// covers both. Arming one leaves the other unarmed: one press on the
/// second run arms it and stops nothing.
#[gpui::test]
fn chat_controls_background_two_workflows_of_one_chat_render_and_arm_apart(
    cx: &mut gpui::TestAppContext,
) {
    let _locale = crate::i18n::tests::locale_lock();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let engine = Arc::new(BackgroundEngine::default());
    let (shell, state) = make_changes_shell(cx, vec![plain_chat("c1")], Vec::new(), true);
    attach_background_engine(&state, engine.clone(), &runtime, cx);
    let visual = mount(&shell, cx);
    pump(visual, &runtime);
    engine.push_background_frame(vec![
        workflow_row("run-a", "c1", "first sweep", 2, 500, 1_000),
        workflow_row("run-b", "c1", "second sweep", 1, 0, 2_000),
    ]);
    pump(visual, &runtime);

    let row = |visual: &mut gpui::VisualTestContext, id: &'static str| {
        visual
            .debug_bounds(bg_selector("act", id))
            .unwrap_or_else(|| panic!("{id}'s row renders"))
    };
    let (first, second) = (row(visual, "run-a"), row(visual, "run-b"));
    assert!(
        first.bottom() <= second.origin.y,
        "both rows stack, oldest first: {first:?} {second:?}"
    );
    assert!(
        visual
            .debug_bounds("chat-controls-background-count")
            .is_none(),
        "two runs still draw no running count"
    );

    // The first press arms the first run alone.
    visual.simulate_click(first.center(), Default::default());
    visual.run_until_parked();
    assert!(engine.actions().is_empty(), "an arm press sends nothing");
    shell.read_with(visual, |shell, _| {
        assert_eq!(armed_run(shell), Some(("c1", "run-a")));
    });

    // The second run is another row: one press on it arms it too, and
    // the first run's arm never confirms on it.
    let second = row(visual, "run-b");
    visual.simulate_click(second.center(), Default::default());
    visual.run_until_parked();
    assert!(
        engine.actions().is_empty(),
        "arming the second run stopped nothing"
    );
    shell.read_with(visual, |shell, _| {
        assert_eq!(armed_run(shell), Some(("c1", "run-b")));
    });
}

// ---- Process log ----

fn log_subscribe_params(engine: &BackgroundEngine) -> Vec<serde_json::Value> {
    engine
        .recorded()
        .into_iter()
        .filter(|(method, _)| method == methods::SUBSCRIBE_BACKGROUND_PROCESS)
        .map(|(_, params)| params)
        .collect()
}

fn push_named_process(engine: &BackgroundEngine, running: bool, exit: Option<i32>) {
    let mut row = process_row("p1", "a", "sleep 30", Some(7), running, exit, 2_000);
    row["name"] = serde_json::json!("sleep job");
    engine.push_background_frame(vec![row]);
}

#[gpui::test]
fn clicking_a_process_row_opens_its_log(cx: &mut gpui::TestAppContext) {
    with_process_log_window(cx, |shell, _, engine, runtime, visual| {
        push_named_process(engine, true, None);
        pump(visual, runtime);
        let row = visual
            .debug_bounds("chat-controls-bg-row-p1")
            .expect("the process row");
        visual.simulate_click(row.center(), Default::default());
        pump(visual, runtime);

        shell.read_with(visual, |shell, cx| {
            assert!(shell.right_pane_open(cx), "the click opens the right pane");
            assert_eq!(shell.process_logs.len(), 1);
            assert!(
                matches!(shell.resolved_right_active(cx), RightSurface::ProcessLog(_)),
                "the log tab is the active surface"
            );
            let title = shell
                .right_surface_rows(cx)
                .into_iter()
                .find(|(surface, _)| matches!(surface, RightSurface::ProcessLog(_)))
                .map(|(_, title)| title.to_string());
            assert_eq!(title.as_deref(), Some("sleep job"));
        });
        assert!(
            visual.debug_bounds("process-log").is_some(),
            "the log grid renders"
        );
        assert!(
            visual.debug_bounds("process-log-command").is_some(),
            "the header shows the command"
        );
        assert!(visual.debug_bounds("process-log-started").is_some());
        let subs = log_subscribe_params(engine);
        assert_eq!(subs.len(), 1, "one subscribe");
        assert_eq!(subs[0]["processId"], "p1");
    });
}

#[gpui::test]
fn closing_the_pane_then_clicking_the_same_row_reopens_it(cx: &mut gpui::TestAppContext) {
    with_process_log_window(cx, |shell, _, engine, runtime, visual| {
        push_named_process(engine, true, None);
        pump(visual, runtime);
        let row = visual
            .debug_bounds("chat-controls-bg-row-p1")
            .expect("the process row");
        visual.simulate_click(row.center(), Default::default());
        pump(visual, runtime);

        shell.update(visual, |shell, cx| shell.toggle_right_pane(cx));
        pump(visual, runtime);
        shell.read_with(visual, |shell, cx| {
            assert!(!shell.right_pane_open(cx), "the pane is closed");
        });
        let row = visual
            .debug_bounds("chat-controls-bg-row-p1")
            .expect("the row is still listed");
        visual.simulate_click(row.center(), Default::default());
        pump(visual, runtime);

        shell.read_with(visual, |shell, cx| {
            assert!(shell.right_pane_open(cx), "the same row reopens the pane");
            assert_eq!(shell.process_logs.len(), 1, "no second log tab");
            let logs = shell
                .right_tabs
                .get("a")
                .map(|tabs| {
                    tabs.iter()
                        .filter(|surface| matches!(surface, RightSurface::ProcessLog(_)))
                        .count()
                })
                .unwrap_or(0);
            assert_eq!(logs, 1);
        });
        assert_eq!(log_subscribe_params(engine).len(), 1);
    });
}

#[gpui::test]
fn the_stop_button_does_not_open_the_log(cx: &mut gpui::TestAppContext) {
    with_process_log_window(cx, |shell, _, engine, runtime, visual| {
        push_named_process(engine, true, None);
        pump(visual, runtime);
        engine.clear_calls();
        let stop = visual
            .debug_bounds("chat-controls-bg-act-p1")
            .expect("the stop button");
        visual.simulate_click(stop.center(), Default::default());
        pump(visual, runtime);

        let kill = engine
            .actions()
            .into_iter()
            .find(|(method, _)| method == methods::KILL_BACKGROUND_PROCESS);
        assert!(kill.is_some(), "the click records KillBackgroundProcess");
        assert!(
            log_subscribe_params(engine).is_empty(),
            "click × records no subscribe"
        );
        shell.read_with(visual, |shell, cx| {
            assert!(shell.process_logs.is_empty());
            assert!(!shell.right_pane_open(cx));
        });
    });
}

#[gpui::test]
fn a_workflow_row_does_not_open_a_log(cx: &mut gpui::TestAppContext) {
    with_process_log_window(cx, |shell, _, engine, runtime, visual| {
        engine.push_background_frame(vec![workflow_row(
            "w1",
            "a",
            "research sweep",
            2,
            10,
            1_000,
        )]);
        pump(visual, runtime);
        let row = visual
            .debug_bounds("chat-controls-bg-row-w1")
            .expect("the workflow row");
        visual.simulate_click(row.center(), Default::default());
        pump(visual, runtime);
        shell.read_with(visual, |shell, cx| {
            assert!(!shell.right_pane_open(cx));
            assert!(shell.process_logs.is_empty());
        });
        assert!(log_subscribe_params(engine).is_empty());
    });
}

#[gpui::test]
fn closing_the_log_tab_leaves_the_process(cx: &mut gpui::TestAppContext) {
    with_process_log_window(cx, |shell, _, engine, runtime, visual| {
        push_named_process(engine, true, None);
        pump(visual, runtime);
        let row = visual
            .debug_bounds("chat-controls-bg-row-p1")
            .expect("the process row");
        visual.simulate_click(row.center(), Default::default());
        pump(visual, runtime);
        let id = shell.read_with(visual, |shell, _| {
            *shell.process_logs.keys().next().expect("the open log")
        });
        shell.update_in(visual, |shell, window, cx| {
            shell.close_right_surface(RightSurface::ProcessLog(id), window, cx);
        });
        pump(visual, runtime);

        assert_eq!(engine.log_subscribers(), 0, "the live stream is gone");
        shell.read_with(visual, |shell, cx| {
            assert!(shell.process_logs.is_empty());
            assert!(
                !shell.right_pane_open(cx),
                "closing the last tab closes the pane (user request)"
            );
            assert!(
                shell
                    .state
                    .read(cx)
                    .background_processes
                    .iter()
                    .any(|row| row.process_id == "p1"),
                "closing the tab leaves the process"
            );
        });
        // The pane is closed with the tab, and the process row — which
        // lives in Chat Controls, not the pane — remains.
        assert!(
            visual.debug_bounds("chat-controls-bg-row-p1").is_some(),
            "the process row remains"
        );
    });
}

#[gpui::test]
fn a_row_leaving_the_list_closes_its_log(cx: &mut gpui::TestAppContext) {
    with_process_log_window(cx, |shell, _, engine, runtime, visual| {
        push_named_process(engine, true, None);
        pump(visual, runtime);
        let row = visual
            .debug_bounds("chat-controls-bg-row-p1")
            .expect("the process row");
        visual.simulate_click(row.center(), Default::default());
        pump(visual, runtime);

        // The exit removes the row by itself; the engine's answer —
        // the frame without it — takes the log with it, pane closed or
        // not.
        push_named_process(engine, false, Some(3));
        pump(visual, runtime);
        assert!(
            engine
                .actions()
                .iter()
                .any(|(method, _)| method == methods::REMOVE_BACKGROUND_PROCESS),
            "the exit frame records RemoveBackgroundProcess"
        );
        shell.update(visual, |shell, cx| shell.toggle_right_pane(cx));
        pump(visual, runtime);

        engine.push_background_frame(Vec::new());
        pump(visual, runtime);
        shell.read_with(visual, |shell, cx| {
            assert!(shell.process_logs.is_empty(), "the log tab is retired");
            assert!(
                !matches!(shell.resolved_right_active(cx), RightSurface::ProcessLog(_)),
                "the active surface falls back"
            );
        });
    });
}

#[gpui::test]
fn a_row_leaving_another_session_closes_that_sessions_log(cx: &mut gpui::TestAppContext) {
    with_process_log_window(cx, |shell, state, engine, runtime, visual| {
        push_named_process(engine, true, None);
        pump(visual, runtime);
        let row = visual
            .debug_bounds("chat-controls-bg-row-p1")
            .expect("the process row");
        visual.simulate_click(row.center(), Default::default());
        pump(visual, runtime);

        state.update(visual, |state, cx| state.select_chat(Some("b".into()), cx));
        pump(visual, runtime);
        engine.push_background_frame(Vec::new());
        pump(visual, runtime);

        shell.read_with(visual, |shell, _| {
            let tabs = shell.right_tabs.get("a").cloned().unwrap_or_default();
            assert!(
                tabs.iter()
                    .all(|surface| !matches!(surface, RightSurface::ProcessLog(_))),
                "the log leaves the session that opened it"
            );
            assert!(
                !matches!(
                    shell.panels.get("a").right_active,
                    RightSurface::ProcessLog(_)
                ),
                "that session's active surface is cleared too"
            );
            assert!(shell.process_logs.is_empty());
        });
    });
}

#[gpui::test]
fn switching_chats_keeps_the_log_on_its_session(cx: &mut gpui::TestAppContext) {
    with_process_log_window(cx, |shell, state, engine, runtime, visual| {
        push_named_process(engine, true, None);
        pump(visual, runtime);
        let row = visual
            .debug_bounds("chat-controls-bg-row-p1")
            .expect("the process row");
        visual.simulate_click(row.center(), Default::default());
        pump(visual, runtime);

        state.update(visual, |state, cx| state.select_chat(Some("b".into()), cx));
        pump(visual, runtime);
        shell.read_with(visual, |shell, cx| {
            assert!(
                shell
                    .right_surface_rows(cx)
                    .iter()
                    .all(|(surface, _)| { !matches!(surface, RightSurface::ProcessLog(_)) }),
                "the other session's strip does not show the log"
            );
        });

        state.update(visual, |state, cx| state.select_chat(Some("a".into()), cx));
        pump(visual, runtime);
        shell.read_with(visual, |shell, cx| {
            assert!(
                shell
                    .right_surface_rows(cx)
                    .iter()
                    .any(|(surface, _)| matches!(surface, RightSurface::ProcessLog(_))),
                "switching back keeps the tab"
            );
            assert!(matches!(
                shell.resolved_right_active(cx),
                RightSurface::ProcessLog(_)
            ));
        });
    });
}
