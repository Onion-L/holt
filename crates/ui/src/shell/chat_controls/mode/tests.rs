//! Mode section tests: the projection and the Exit RPCs.

use holt_proto::{ChatPlanState, PermissionMode};
use std::sync::Arc;

use super::*;
use crate::shell::chat_controls::tests::common::{
    ControlsView, RecordingEngine, make_shell, plain_chat, pump,
};

#[test]
fn chat_controls_mode_projection_names_active_modes_only() {
    let _locale = crate::i18n::tests::locale_lock();
    let mut chat = plain_chat("mode");
    assert!(mode_control_for(&chat).is_none());
    chat.plan_mode = Some(ChatPlanState {
        entry_permission_mode: PermissionMode::AutoReview,
    });
    let plan = mode_control_for(&chat).expect("Plan Mode");
    assert_eq!(plan.method, methods::EXIT_PLAN_MODE);
    assert!(
        plan.blurb
            .contains(crate::pickers::mode_label(PermissionMode::AutoReview).as_ref())
    );
    chat.provider_mode = true;
    assert_eq!(
        mode_control_for(&chat)
            .expect("Plan wins deterministically")
            .method,
        methods::EXIT_PLAN_MODE
    );
    chat.plan_mode = None;
    assert_eq!(
        mode_control_for(&chat).expect("Provider Mode").method,
        methods::EXIT_PROVIDER_MODE
    );
}

#[gpui::test]
fn chat_controls_mode_exit_uses_existing_plan_and_provider_rpcs(cx: &mut gpui::TestAppContext) {
    let _locale = crate::i18n::tests::locale_lock();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let engine = Arc::new(RecordingEngine::default());
    let mut chat = plain_chat("mode-chat");
    chat.plan_mode = Some(ChatPlanState {
        entry_permission_mode: PermissionMode::ConfirmChanges,
    });
    let (shell, state) = make_shell(cx, vec![chat], Vec::new(), true);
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
    let exit = visual
        .debug_bounds("chat-controls-mode-exit")
        .expect("Plan exit");
    visual.simulate_click(exit.center(), Default::default());
    pump(visual, &runtime);

    state.update(visual, |state, cx| {
        state.chats[0].plan_mode = None;
        state.chats[0].provider_mode = true;
        cx.notify();
    });
    pump(visual, &runtime);
    let exit = visual
        .debug_bounds("chat-controls-mode-exit")
        .expect("Provider exit");
    visual.simulate_click(exit.center(), Default::default());
    pump(visual, &runtime);

    let calls = engine.calls.lock().expect("recorded RPC lock");
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0, methods::EXIT_PLAN_MODE);
    assert_eq!(calls[0].1, serde_json::json!({"chatId": "mode-chat"}));
    assert_eq!(calls[1].0, methods::EXIT_PROVIDER_MODE);
    assert_eq!(calls[1].1, serde_json::json!({"chatId": "mode-chat"}));
}
