//! Read-only Todo projection for Chat Controls.
//!
//! The Transcript's `TodoCard` remains the durable record. Chat Controls
//! projects the latest card until the next user record (including a Goal
//! continuation) retires it; Rewind and EditLastMessage therefore need no
//! separate invalidation path.

use gpui::{AnyElement, App, SharedString, div, prelude::*, px};
use holt_doc::{MessagePart, MessageRole, SessionMessageEntry, TodoCardItem, TodoItemStatus};

use crate::motion;
use crate::theme::Theme;

/// The first five rows plus the current row are visible before expansion.
pub(super) const COLLAPSED_ROWS: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TodoList {
    pub(super) card_id: String,
    pub(super) items: Vec<TodoCardItem>,
    pub(super) live: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TodoProgress {
    pub(super) done: usize,
    /// Tasks eligible for completion: cancelled tasks leave the denominator.
    pub(super) total: usize,
    pub(super) cancelled: usize,
    pub(super) all_cancelled: bool,
}

impl TodoProgress {
    pub(super) fn fraction(self) -> f32 {
        self.done as f32 / self.total.max(1) as f32
    }
}

/// Project the latest TodoCard, stopping at the first following user entry.
/// Goal continuations are user entries too, so the boundary lands when the
/// Transcript record appears rather than when a paused queue admits it.
pub(super) fn current_todo(transcript: &[SessionMessageEntry]) -> Option<TodoList> {
    for entry in transcript.iter().rev() {
        if entry.role == MessageRole::User {
            return None;
        }
        if let Some(part) = entry
            .parts
            .iter()
            .rev()
            .find(|part| matches!(part, MessagePart::TodoCard { .. }))
        {
            let MessagePart::TodoCard { id, items } = part else {
                unreachable!("the TodoCard predicate matched this part")
            };
            return (!items.is_empty()).then(|| TodoList {
                card_id: format!("{}#{}", entry.id, id),
                items: items.clone(),
                live: entry.status == Some(holt_doc::MessageStatus::Streaming),
            });
        }
    }
    None
}

pub(super) fn progress(items: &[TodoCardItem]) -> TodoProgress {
    let done = items
        .iter()
        .filter(|item| item.status == TodoItemStatus::Done)
        .count();
    let cancelled = items
        .iter()
        .filter(|item| item.status == TodoItemStatus::Cancelled)
        .count();
    TodoProgress {
        done,
        total: items.len() - cancelled,
        cancelled,
        all_cancelled: !items.is_empty() && cancelled == items.len(),
    }
}

/// Preserve Transcript order while ensuring the current row survives the
/// five-row fold. A late current row makes six visible rows, not a replacement
/// for one of the first five.
pub(super) fn visible_indices(items: &[TodoCardItem], expanded: bool) -> Vec<usize> {
    if expanded || items.len() <= COLLAPSED_ROWS {
        return (0..items.len()).collect();
    }
    let current = items
        .iter()
        .position(|item| item.status == TodoItemStatus::InProgress)
        .or_else(|| {
            items
                .iter()
                .position(|item| item.status == TodoItemStatus::Pending)
        });
    let mut indices: Vec<usize> = (0..COLLAPSED_ROWS).collect();
    if let Some(current) = current.filter(|index| *index >= COLLAPSED_ROWS) {
        indices.push(current);
        indices.sort_unstable();
    }
    indices
}

/// One item's status glyph. Unknown remains visibly unfinished; it never
/// contributes to the done count.
pub(super) fn status_glyph(
    status: TodoItemStatus,
    live: bool,
    theme: &Theme,
    view: gpui::EntityId,
    cx: &mut App,
) -> gpui::Div {
    let frame = div()
        .flex_none()
        .w(px(16.0))
        .pt(px(3.0))
        .flex()
        .justify_center();
    match status {
        TodoItemStatus::Pending | TodoItemStatus::Unknown => frame.child(
            div()
                .size(px(10.0))
                .rounded_full()
                .border_1()
                .border_color(theme.hairline(0.28)),
        ),
        TodoItemStatus::InProgress => {
            let dot_opacity = if live {
                0.35 + 0.65 * motion::pulse_wave(motion::pulse_delta(&motion::DOT_PULSE, view, cx))
            } else {
                1.0
            };
            frame.child(
                div()
                    .size(px(11.0))
                    .rounded_full()
                    .border_1()
                    .border_color(theme.accent.opacity(0.45))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .size(px(6.0))
                            .rounded_full()
                            .bg(theme.accent)
                            .opacity(dot_opacity),
                    ),
            )
        }
        TodoItemStatus::Done => frame.child(
            crate::icons::icon(crate::icons::CHECK)
                .size(px(12.0))
                .text_color(crate::theme::AccentColor::Green.primary(theme.appearance)),
        ),
        TodoItemStatus::Cancelled => frame.child(
            div()
                .w(px(8.0))
                .h(px(1.5))
                .mt(px(5.0))
                .rounded_full()
                .bg(theme.text_faint),
        ),
    }
}

pub(super) fn todo_row(
    list: &TodoList,
    index: usize,
    theme: &Theme,
    view: gpui::EntityId,
    cx: &mut App,
) -> AnyElement {
    let item = &list.items[index];
    let settled = matches!(
        item.status,
        TodoItemStatus::Done | TodoItemStatus::Cancelled
    );
    div()
        .id(SharedString::from(format!(
            "chat-controls-todo-row-{index}"
        )))
        .debug_selector(move || format!("chat-controls-todo-row-{index}"))
        .min_h(px(24.0))
        .py(px(2.0))
        .flex()
        .flex_row()
        .items_start()
        .gap(px(7.0))
        .child(status_glyph(item.status, list.live, theme, view, cx))
        .child(
            div()
                .min_w_0()
                .flex_1()
                .line_clamp(2)
                .text_size(crate::typography::ui_rems(13.0))
                .line_height(px(18.0))
                .text_color(match item.status {
                    TodoItemStatus::InProgress => theme.text,
                    TodoItemStatus::Pending | TodoItemStatus::Unknown => theme.text_muted,
                    TodoItemStatus::Done | TodoItemStatus::Cancelled => theme.text_faint,
                })
                .when(settled, |el| el.line_through())
                .child(SharedString::from(item.title.clone())),
        )
        .when(item.status == TodoItemStatus::Unknown, |el| {
            el.child(
                div()
                    .flex_none()
                    .pt(px(2.0))
                    .text_size(crate::typography::ui_rems(10.5))
                    .text_color(theme.text_faint)
                    .child(crate::i18n::t!("chat_controls.todo_unknown")),
            )
        })
        .into_any_element()
}

pub(super) fn todo_ring(fraction: f32, theme: &Theme) -> AnyElement {
    crate::loaders::progress_ring(fraction, 14.0, 1.5, theme.ink(0.12), theme.accent)
        .flex_none()
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use holt_doc::MessageStatus;

    fn entry(id: &str, role: MessageRole, status: Option<MessageStatus>) -> SessionMessageEntry {
        SessionMessageEntry {
            id: id.into(),
            role,
            parts: Vec::new(),
            created_at: 0,
            device_id: "dev".into(),
            status,
            continuation_of: None,
        }
    }

    fn with_card(
        id: &str,
        status: Option<MessageStatus>,
        items: Vec<(&str, TodoItemStatus)>,
    ) -> SessionMessageEntry {
        let mut entry = entry(id, MessageRole::Assistant, status);
        entry.parts.push(MessagePart::TodoCard {
            id: "call-1-card".into(),
            items: items
                .into_iter()
                .map(|(title, status)| TodoCardItem {
                    title: title.to_string(),
                    status,
                })
                .collect(),
        });
        entry
    }

    fn todo_transcript() -> Vec<SessionMessageEntry> {
        vec![
            entry("u1", MessageRole::User, None),
            with_card(
                "r1",
                Some(MessageStatus::Streaming),
                vec![
                    ("map", TodoItemStatus::Done),
                    ("ship", TodoItemStatus::InProgress),
                ],
            ),
        ]
    }

    #[test]
    fn todo_projection_reads_latest_write_and_liveness() {
        let list = current_todo(&todo_transcript()).expect("live TodoCard");
        assert_eq!(list.card_id, "r1#call-1-card");
        assert_eq!(list.items.len(), 2);
        assert!(list.live);

        let mut settled = todo_transcript();
        settled[1].status = Some(MessageStatus::Complete);
        assert!(!current_todo(&settled).expect("settled TodoCard").live);
        assert!(current_todo(&[with_card("r1", None, vec![])]).is_none());
    }

    #[test]
    fn todo_user_and_goal_continuation_records_retire_the_old_list_before_admission() {
        for mut continuation in [
            entry("u2", MessageRole::User, None),
            entry("goal-2", MessageRole::User, None),
        ] {
            if continuation.id == "goal-2" {
                continuation.parts.push(MessagePart::GoalRound {
                    id: "g0".into(),
                    round: holt_proto::GoalRoundKind::Continue(2),
                    reason: "keep checking".into(),
                });
            }
            let mut transcript = todo_transcript();
            transcript[1].status = Some(MessageStatus::Complete);
            transcript.push(continuation);
            assert!(
                current_todo(&transcript).is_none(),
                "the record boundary must not depend on queue admission"
            );
        }
    }

    #[test]
    fn todo_rewind_and_edit_follow_the_transcript_snapshot() {
        let mut transcript = todo_transcript();
        transcript.push(entry("u2", MessageRole::User, None));
        transcript.push(with_card(
            "r2",
            Some(MessageStatus::Complete),
            vec![("new work", TodoItemStatus::Done)],
        ));
        assert_eq!(
            current_todo(&transcript).expect("second list").card_id,
            "r2#call-1-card"
        );

        // Rewind restores the earlier snapshot and its earlier list.
        transcript.truncate(2);
        assert_eq!(
            current_todo(&transcript).expect("rewound list").card_id,
            "r1#call-1-card"
        );

        // EditLastMessage prunes the response; the just-edited user record is
        // itself the retirement boundary, even before a replacement Turn.
        transcript.truncate(1);
        transcript[0].parts.push(MessagePart::Text {
            id: "t0".into(),
            text: "edited prompt".into(),
        });
        assert!(current_todo(&transcript).is_none());
    }

    #[test]
    fn todo_progress_excludes_cancelled_and_never_counts_unknown_as_done() {
        let list = with_card(
            "r1",
            None,
            vec![
                ("done", TodoItemStatus::Done),
                ("cancelled", TodoItemStatus::Cancelled),
                ("unknown", TodoItemStatus::Unknown),
                ("pending", TodoItemStatus::Pending),
            ],
        );
        let MessagePart::TodoCard { items, .. } = &list.parts[0] else {
            unreachable!()
        };
        let progress = progress(items);
        assert_eq!(progress.done, 1);
        assert_eq!(progress.total, 3);
        assert_eq!(progress.cancelled, 1);
        assert!(!progress.all_cancelled);
        assert_eq!(progress.fraction(), 1.0 / 3.0);
    }

    #[test]
    fn todo_all_cancelled_has_no_zero_over_zero_progress() {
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
        let progress = progress(&items);
        assert!(progress.all_cancelled);
        assert_eq!(
            (progress.done, progress.total, progress.cancelled),
            (0, 0, 2)
        );
    }

    #[test]
    fn todo_long_list_shows_first_five_and_current_until_expanded() {
        let items: Vec<TodoCardItem> = (0..12)
            .map(|index| TodoCardItem {
                title: format!("task {index}"),
                status: if index == 9 {
                    TodoItemStatus::InProgress
                } else {
                    TodoItemStatus::Pending
                },
            })
            .collect();
        assert_eq!(visible_indices(&items, false), vec![0, 1, 2, 3, 4, 9]);
        assert_eq!(visible_indices(&items, true), (0..12).collect::<Vec<_>>());
    }
}
