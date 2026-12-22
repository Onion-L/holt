//! Todo section tests: the read-only list's expand toggle and the
//! all-cancelled count label.

use holt_doc::{TodoCardItem, TodoItemStatus};

use super::*;
use crate::shell::chat_controls::tests::common::{
    ControlsView, long_todos, make_shell, plain_chat, todo_transcript,
};

#[gpui::test]
fn chat_controls_todo_long_list_is_read_only_and_expands_without_dismiss(
    cx: &mut gpui::TestAppContext,
) {
    let _locale = crate::i18n::tests::locale_lock();
    let (shell, _state) = make_shell(
        cx,
        vec![plain_chat("todo-chat")],
        todo_transcript(long_todos()),
        true,
    );
    let (_view, visual) = cx.add_window_view(|_, cx| {
        let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
        ControlsView {
            shell: shell.clone(),
            _observe,
        }
    });
    assert!(visual.debug_bounds("chat-controls-todo-section").is_some());
    assert!(visual.debug_bounds("chat-controls-todo-progress").is_some());
    assert!(
        visual
            .debug_bounds("chat-controls-todo-cancelled")
            .is_some()
    );
    assert!(visual.debug_bounds("chat-controls-todo-row-4").is_some());
    assert!(visual.debug_bounds("chat-controls-todo-row-9").is_some());
    assert!(visual.debug_bounds("chat-controls-todo-row-10").is_none());
    for forbidden in [
        "chat-controls-todo-dismiss",
        "todo-capsule-close",
        "todo-capsule-card",
        "goal-card-todo-dismiss",
    ] {
        assert!(visual.debug_bounds(forbidden).is_none());
    }

    let toggle = visual
        .debug_bounds("chat-controls-todo-toggle")
        .expect("Show all");
    visual.simulate_click(toggle.center(), Default::default());
    visual.run_until_parked();
    assert!(visual.debug_bounds("chat-controls-todo-row-11").is_some());
    let toggle = visual
        .debug_bounds("chat-controls-todo-toggle")
        .expect("Show fewer");
    visual.simulate_click(toggle.center(), Default::default());
    visual.run_until_parked();
    assert!(visual.debug_bounds("chat-controls-todo-row-11").is_none());
    assert!(visual.debug_bounds("chat-controls-todo-section").is_some());
}

#[test]
fn chat_controls_todo_all_cancelled_uses_a_label_not_zero_over_zero() {
    let _locale = crate::i18n::tests::locale_lock();
    let items = vec![
        TodoCardItem {
            title: "one".into(),
            status: TodoItemStatus::Cancelled,
        },
        TodoCardItem {
            title: "two".into(),
            status: TodoItemStatus::Cancelled,
        },
    ];
    let progress = todo_list::progress(&items);
    assert_eq!(
        todo_count_label(progress),
        SharedString::from(t!("chat_controls.all_cancelled").into_owned())
    );
    assert!(!todo_count_label(progress).contains("0/0"));
}
