//! The Chat Controls Todo section: the Turn's task list read-only, with its
//! progress count, a per-list expand toggle and its own scroll viewport.
//! Projection and progress come from [`super::todo_list`].

use super::*;

pub(super) const TODO_ROW_MIN_HEIGHT: f32 = 24.0;

fn todo_count_label(progress: TodoProgress) -> SharedString {
    if progress.all_cancelled {
        t!("chat_controls.all_cancelled").into()
    } else {
        format!("{}/{}", progress.done, progress.total).into()
    }
}

impl Shell {
    pub(super) fn chat_controls_todo_section(
        &mut self,
        todo: &TodoList,
        body_max_height: f32,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let progress = todo_list::progress(&todo.items);
        let card_id = todo.card_id.clone();
        let expanded = self.chat_controls_todo_expanded.as_deref() == Some(&card_id);
        let indices = todo_list::visible_indices(&todo.items, expanded);
        let row_count = indices.len();
        let view = cx.entity_id();
        let rows = indices
            .into_iter()
            .map(|index| todo_list::todo_row(todo, index, theme, view, cx));
        let toggle_card = card_id.clone();
        let mut header = div()
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .child(
                crate::icons::icon(crate::icons::CHECKLIST)
                    .size(px(14.0))
                    .flex_none()
                    .text_color(if todo.live {
                        theme.accent
                    } else {
                        theme.text_muted
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(crate::typography::ui_rems(13.0))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme.text)
                    .child(t!("notifications_status.todo.todo")),
            );
        if !progress.all_cancelled {
            header = header.child(todo_list::todo_ring(progress.fraction(), theme));
        }
        header = header.child(
            div()
                .debug_selector(|| "chat-controls-todo-progress".into())
                .flex_none()
                .font_family(theme.font_mono.clone())
                .text_size(crate::typography::ui_rems(11.5))
                .text_color(theme.text_faint)
                .child(todo_count_label(progress)),
        );
        let mut section = div()
            .debug_selector(|| "chat-controls-todo-section".into())
            .w_full()
            .flex_initial()
            .min_h_0()
            .px(px(12.0))
            .py(px(10.0))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(header);
        if progress.cancelled > 0 && !progress.all_cancelled {
            section = section.child(
                div()
                    .debug_selector(|| "chat-controls-todo-cancelled".into())
                    .flex_none()
                    .pl(px(20.0))
                    .text_size(crate::typography::ui_rems(11.0))
                    .text_color(theme.text_faint)
                    .child(t!(
                        "chat_controls.cancelled_count",
                        count = progress.cancelled
                    )),
            );
        }
        let floor_rows = if body_max_height >= MIN_BODY_FOR_LIST_FLOOR {
            row_count.min(SCROLL_LIST_FLOOR_ROWS)
        } else {
            0
        };
        let min_h = floor_rows as f32 * TODO_ROW_MIN_HEIGHT;
        let todo_scroll = self.chat_controls_todo_scroll.clone();
        section = section.child(
            scrollable_section_list("chat-controls-todo-list", min_h, &todo_scroll).children(rows),
        );
        if todo.items.len() > todo_list::COLLAPSED_ROWS {
            section = section.child(
                div()
                    .id("chat-controls-todo-toggle")
                    .debug_selector(|| "chat-controls-todo-toggle".into())
                    .flex_none()
                    .self_start()
                    .ml(px(20.0))
                    .px(px(5.0))
                    .py(px(3.0))
                    .rounded(px(5.0))
                    .cursor_pointer()
                    .hover(|el| el.bg(crate::theme::ink(0.06)))
                    .text_size(crate::typography::ui_rems(11.5))
                    .text_color(theme.text_muted)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.chat_controls_todo_scroll
                            .set_offset(gpui::Point::default());
                        if this.chat_controls_todo_expanded.as_deref() == Some(&toggle_card) {
                            this.chat_controls_todo_expanded = None;
                        } else {
                            this.chat_controls_todo_expanded = Some(toggle_card.clone());
                        }
                        cx.notify();
                    }))
                    .child(if expanded {
                        t!("chat_controls.show_fewer")
                    } else {
                        t!("chat_controls.show_all", count = todo.items.len())
                    }),
            );
        }
        section.into_any_element()
    }
}

#[cfg(test)]
mod tests;
