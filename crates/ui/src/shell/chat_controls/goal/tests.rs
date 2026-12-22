//! Goal section tests: status copy, Pause / armed Resume / Stop, and
//! the arm's lapse and chat-switch retire.

use std::sync::Arc;

use super::*;
use crate::shell::chat_controls::tests::common::{
    ControlsView, RecordingEngine, goal, make_shell, plain_chat, pump, set_phase,
};
use crate::state::AppState;

/// The Goal Resume arm's window, as the tests hand it to `armed_for`.
const ARM: Duration = Duration::from_millis(Shell::GOAL_RESUME_ARM_MS);

#[test]
fn chat_controls_goal_phase_labels_keep_real_phase_and_round() {
    let _locale = crate::i18n::tests::locale_lock();
    let active = goal(GoalStatus::Active, "g");
    for phase in [
        LoopPhase::Starting,
        LoopPhase::Queued,
        LoopPhase::Working,
        LoopPhase::Checking,
        LoopPhase::Stopping,
        LoopPhase::Paused,
        LoopPhase::Blocked,
        LoopPhase::AwaitingAnswer,
    ] {
        let label = goal_status_label(&active, phase);
        assert!(!label.is_empty(), "missing label for {phase:?}");
        if phase != LoopPhase::Starting {
            assert!(label.contains('3'), "{phase:?} lost its round: {label}");
        }
    }
    let blocked = goal_status_label(&active, LoopPhase::Blocked);
    assert!(blocked.contains(t!("sidebar_spaces.state_card.status_blocked").as_ref()));
}

#[gpui::test]
fn chat_controls_goal_has_no_form_pause_immediate_resume_armed_stop_confirmed(
    cx: &mut gpui::TestAppContext,
) {
    let _locale = crate::i18n::tests::locale_lock();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let engine = Arc::new(RecordingEngine::default());
    let mut chat = plain_chat("goal-chat");
    chat.goal = Some(goal(GoalStatus::Active, "first-goal"));
    let (shell, state) = make_shell(cx, vec![chat], Vec::new(), true);
    state.update(cx, |state, _| {
        set_phase(state, "first-goal", LoopPhase::Working)
    });
    let client = {
        let _guard = runtime.enter();
        holt_rpc::memory_client(engine.clone())
    };
    state.update(cx, |state, cx| state.attach_test_engine(client, cx));
    let (_view, visual) = cx.add_window_view(|_, cx| {
        let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
        ControlsView {
            shell: shell.clone(),
            _observe,
        }
    });
    assert!(visual.debug_bounds("chat-controls-goal-section").is_some());
    assert!(
        visual
            .debug_bounds("chat-controls-goal-objective")
            .is_some()
    );
    assert!(visual.debug_bounds("chat-controls-goal-verified").is_some());
    assert!(visual.debug_bounds("chat-controls-goal-reason").is_some());
    for forbidden in [
        "chat-controls-goal-input",
        "chat-controls-goal-create",
        "chat-controls-goal-edit",
        "chat-controls-goal-save-paused",
        "goal-card-create",
        "goal-card-edit",
        "goal-editor",
        "chat-controls-close",
    ] {
        assert!(
            visual.debug_bounds(forbidden).is_none(),
            "forbidden {forbidden}"
        );
    }

    let toggle = visual
        .debug_bounds("chat-controls-trigger")
        .expect("close from the Titlebar icon");
    visual.simulate_click(toggle.center(), Default::default());
    pump(visual, &runtime);
    assert!(engine.calls.lock().expect("RPC lock").is_empty());
    assert!(visual.debug_bounds("chat-controls-goal-section").is_none());
    state.read_with(visual, |state, _| {
        assert_eq!(
            state.chats[0].goal.as_ref().expect("Goal remains").status,
            GoalStatus::Active
        );
    });
    let trigger = visual
        .debug_bounds("chat-controls-trigger")
        .expect("reopen from Titlebar");
    visual.simulate_click(trigger.center(), Default::default());
    pump(visual, &runtime);
    assert!(visual.debug_bounds("chat-controls-goal-section").is_some());

    let pause = visual
        .debug_bounds("chat-controls-goal-pause")
        .expect("Pause");
    visual.simulate_click(pause.center(), Default::default());
    pump(visual, &runtime);
    state.update(visual, |state, cx| {
        let current = state.chats[0].goal.as_mut().expect("Goal");
        current.status = GoalStatus::Paused;
        current.generation = Some("paused-goal".into());
        set_phase(state, "paused-goal", LoopPhase::Paused);
        cx.notify();
    });
    pump(visual, &runtime);
    let resume = visual
        .debug_bounds("chat-controls-goal-pause")
        .expect("Resume");
    // Resume sits where Pause just was: the first click only arms, so a
    // click landing as the status flips cannot start a round at once
    // (v0.11.0 feedback: it resumed from a stale Todo).
    visual.simulate_click(resume.center(), Default::default());
    pump(visual, &runtime);
    assert_eq!(
        engine.calls.lock().expect("RPC lock").len(),
        1,
        "the arm sends nothing"
    );
    shell.read_with(visual, |shell, _| {
        assert!(
            shell
                .goal_resume_arm
                .as_ref()
                .is_some_and(|arm| arm.armed_for("goal-chat", Some("paused-goal"), ARM)),
            "armed on the paused generation"
        );
    });
    visual.simulate_click(resume.center(), Default::default());
    pump(visual, &runtime);
    shell.read_with(visual, |shell, _| assert!(shell.goal_resume_arm.is_none()));
    assert_eq!(
        engine.calls.lock().expect("RPC lock").len(),
        2,
        "the confirming click resumes"
    );

    let stop = visual
        .debug_bounds("chat-controls-goal-stop")
        .expect("Stop");
    visual.simulate_click(stop.center(), Default::default());
    assert!(visual.has_pending_prompt());
    visual.simulate_prompt_answer(t!("sidebar_spaces.state_card.cancel").as_ref());
    pump(visual, &runtime);
    assert_eq!(engine.calls.lock().expect("RPC lock").len(), 2);

    visual.simulate_click(stop.center(), Default::default());
    visual.simulate_prompt_answer(t!("sidebar_spaces.state_card.clear_confirm_action").as_ref());
    pump(visual, &runtime);
    let calls = engine.calls.lock().expect("RPC lock");
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0].0, methods::SET_GOAL_PAUSED);
    assert_eq!(calls[0].1["paused"], true);
    assert_eq!(calls[0].1["expectedGeneration"], "first-goal");
    assert_eq!(calls[1].0, methods::SET_GOAL_PAUSED);
    assert_eq!(calls[1].1["paused"], false);
    assert_eq!(calls[1].1["expectedGeneration"], "paused-goal");
    assert_eq!(calls[2].0, methods::CLEAR_GOAL);
    assert_eq!(calls[2].1["expectedGeneration"], "paused-goal");
    drop(calls);

    // Completion/Stop removes the whole section, even while old cleanup
    // activity is still settling. Transcript entries are untouched.
    state.update(visual, |state, cx| {
        state.chats[0].goal = None;
        state.message_queue = Some(holt_proto::MessageQueue {
            goal_activity: Some(holt_proto::GoalActivity {
                generation: None,
                phase: LoopPhase::Stopping,
            }),
            ..Default::default()
        });
        cx.notify();
    });
    visual.run_until_parked();
    assert!(visual.debug_bounds("chat-controls-goal-section").is_none());
    assert!(visual.debug_bounds("chat-controls-goal-pause").is_none());
}

#[gpui::test]
fn chat_controls_goal_resume_arm_lapses_and_clears_on_a_chat_switch(cx: &mut gpui::TestAppContext) {
    let _locale = crate::i18n::tests::locale_lock();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let engine = Arc::new(RecordingEngine::default());
    let mut chat = plain_chat("goal-chat");
    chat.goal = Some(goal(GoalStatus::Paused, "paused-goal"));
    let (shell, state) = make_shell(cx, vec![chat, plain_chat("other-chat")], Vec::new(), true);
    let client = {
        let _guard = runtime.enter();
        holt_rpc::memory_client(engine.clone())
    };
    state.update(cx, |state, cx| state.attach_test_engine(client, cx));
    let (_view, visual) = cx.add_window_view(|_, cx| {
        let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
        ControlsView {
            shell: shell.clone(),
            _observe,
        }
    });
    pump(visual, &runtime);
    let calls = |engine: &Arc<RecordingEngine>| engine.calls.lock().expect("RPC lock").len();
    // Resume is offered only once the Paused phase is on screen; the
    // engine's opening frames carry none, so the test puts it back
    // whenever it needs the button live.
    let show_paused = |visual: &mut gpui::VisualTestContext, state: &gpui::Entity<AppState>| {
        state.update(visual, |state, cx| {
            set_phase(state, "paused-goal", LoopPhase::Paused);
            cx.notify();
        });
        pump(visual, &runtime);
    };
    let resume_slot = |visual: &mut gpui::VisualTestContext| {
        visual
            .debug_bounds("chat-controls-goal-pause")
            .expect("Resume")
    };
    show_paused(visual, &state);

    // Arm; past the window the timer retires it, and a press re-arms
    // instead of resuming.
    let resume = resume_slot(visual);
    visual.simulate_click(resume.center(), Default::default());
    visual.run_until_parked();
    shell.read_with(visual, |shell, _| assert!(shell.goal_resume_arm.is_some()));
    visual
        .executor()
        .advance_clock(Duration::from_millis(Shell::GOAL_RESUME_ARM_MS));
    visual.run_until_parked();
    shell.read_with(visual, |shell, _| {
        assert!(shell.goal_resume_arm.is_none(), "lapsed")
    });
    let resume = resume_slot(visual);
    visual.simulate_click(resume.center(), Default::default());
    visual.run_until_parked();
    shell.read_with(visual, |shell, _| {
        assert!(shell.goal_resume_arm.is_some(), "re-armed")
    });
    assert_eq!(calls(&engine), 0, "still nothing sent");

    // Switching chats retires the arm: back here, one press arms afresh
    // and only the next resumes, with the current generation.
    state.update(visual, |state, cx| {
        state.select_chat(Some("other-chat".into()), cx)
    });
    pump(visual, &runtime);
    shell.read_with(visual, |shell, _| {
        assert!(shell.goal_resume_arm.is_none(), "the switch cleared it")
    });
    state.update(visual, |state, cx| {
        state.select_chat(Some("goal-chat".into()), cx)
    });
    pump(visual, &runtime);
    show_paused(visual, &state);
    let resume = resume_slot(visual);
    visual.simulate_click(resume.center(), Default::default());
    visual.run_until_parked();
    assert_eq!(calls(&engine), 0, "one press only re-arms");
    let resume = resume_slot(visual);
    visual.simulate_click(resume.center(), Default::default());
    pump(visual, &runtime);
    assert_eq!(calls(&engine), 1);
    let calls = engine.calls.lock().expect("RPC lock");
    assert_eq!(calls[0].0, methods::SET_GOAL_PAUSED);
    assert_eq!(calls[0].1["paused"], false);
    assert_eq!(calls[0].1["expectedGeneration"], "paused-goal");
}

#[test]
fn chat_controls_goal_reason_surfaces_verifier_failure_without_raw_error() {
    let _locale = crate::i18n::tests::locale_lock();
    let mut failing = goal(GoalStatus::Active, "g");
    failing.last_reason = Some("garbled provider output".into());
    failing.eval_failures = 2;
    let reason = goal_reason_line(&failing).expect("retry reason");
    assert!(reason.contains("2/3"));
    assert!(!reason.contains("garbled"));
}
