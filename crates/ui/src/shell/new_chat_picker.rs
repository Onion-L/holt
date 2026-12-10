//! The New Chat project picker: a centered palette summoned by the sidebar's
//! New chat row (and ⌘N) that asks which project the next session belongs to.
//! Picking a project opens the new-session canvas there; "No project" is the
//! Home space (ADR-home-space-for-project-less-chats).
//!
//! Projects list in [`AppState::spaces_sorted`] order, except that the current
//! project leads an unsearched list. "No project" rides directly after that
//! lead (first when there is none). Numeric chords follow the project order —
//! row hints read the live jump-session keymap, and ⌘N maps to "No project"
//! while the palette is open.

use super::*;

use holt_proto::HOME_SPACE_ID;

use crate::i18n::t;

/// The open New Chat project picker.
pub(super) struct NewChatPicker {
    search: Entity<ComposerInput>,
    /// Keyboard highlight within the displayed rows.
    active: Option<usize>,
    /// Tracked on the card (`track_focus`) — the palette's keyboard path
    /// while the search input holds focus.
    focus: gpui::FocusHandle,
    list_scroll: gpui::ScrollHandle,
    focus_pending: bool,
    _search_events: Subscription,
}

/// One displayed row. `slot` is the project's zero-based position among the
/// currently listed projects (what the numeric chord opens), never its visual
/// row index — "No project" may sit between projects without consuming a
/// number.
#[derive(Clone, Debug, PartialEq, Eq)]
enum NewChatPickerRow {
    Space { id: String, slot: usize },
    NoProject,
}

impl Shell {
    /// Open the project picker over the current route. The route itself moves
    /// only once a project is picked (`new_session_in_space`), so dismissing
    /// the palette leaves the user where they were.
    pub(super) fn open_new_chat_picker(&mut self, cx: &mut Context<Self>) {
        self.close_nav_menu(cx);
        self.close_menu_bar(cx);
        let search = cx.new(|cx| {
            ComposerInput::with_context(
                t!("pickers_dialogs.new_chat.search_placeholder"),
                "PaletteSearch",
                cx,
            )
        });
        let search_events = cx.subscribe(&search, |this: &mut Shell, _, event, cx| {
            if matches!(event, ComposerInputEvent::Edited) {
                let rows = this.new_chat_picker_rows(cx);
                if let Some(picker) = this.new_chat_picker.as_mut() {
                    picker.active = (!rows.is_empty()).then_some(0);
                }
                cx.notify();
            }
        });
        self.new_chat_picker = Some(NewChatPicker {
            search,
            active: None,
            focus: cx.focus_handle(),
            list_scroll: gpui::ScrollHandle::new(),
            focus_pending: true,
            _search_events: search_events,
        });
        let active = self.new_chat_picker_initial_active(cx);
        if let Some(picker) = self.new_chat_picker.as_mut() {
            picker.active = active;
        }
        cx.notify();
    }

    pub(super) fn close_new_chat_picker(&mut self, cx: &mut Context<Self>) {
        if self.new_chat_picker.take().is_some() {
            cx.notify();
        }
    }

    /// The project the palette opens on: the sidebar's active filter, else the
    /// state's current pick. Home reads as "No project".
    fn new_chat_picker_current_space(&self, cx: &App) -> Option<String> {
        let state = self.state.read(cx);
        self.settings
            .space_filter
            .clone()
            .filter(|id| state.space_row(id).is_some())
            .or_else(|| state.selected_space.clone())
    }

    fn new_chat_picker_rows(&self, cx: &App) -> Vec<NewChatPickerRow> {
        let state = self.state.read(cx);
        let query = self
            .new_chat_picker
            .as_ref()
            .map(|picker| picker.search.read(cx).text().trim().to_string())
            .unwrap_or_default();
        let mut projects: Vec<holt_proto::Space> = state
            .spaces_sorted()
            .into_iter()
            .filter(|space| space.id != HOME_SPACE_ID)
            .cloned()
            .collect();
        if !query.is_empty() {
            let names: Vec<String> = projects
                .iter()
                .map(|space| space.display_name().to_string())
                .collect();
            projects = popover::filter_indices(&query, &names)
                .into_iter()
                .map(|ix| projects[ix].clone())
                .collect();
        } else if let Some(current) = self.new_chat_picker_current_space(cx)
            && current != HOME_SPACE_ID
            && let Some(ix) = projects.iter().position(|space| space.id == current)
        {
            let current = projects.remove(ix);
            projects.insert(0, current);
        }
        let mut rows: Vec<NewChatPickerRow> = projects
            .into_iter()
            .enumerate()
            .map(|(slot, space)| NewChatPickerRow::Space { id: space.id, slot })
            .collect();
        let no_project = t!("pickers_dialogs.space.no_project");
        let show_no_project =
            query.is_empty() || popover::match_rank(&query, &no_project).is_some();
        if show_no_project {
            // The current project leads, so the project-less option sits right
            // after it; with no current project it leads instead.
            let after_current = matches!(
                (rows.first(), self.new_chat_picker_current_space(cx).as_deref()),
                (Some(NewChatPickerRow::Space { id, .. }), Some(current)) if id == current
            );
            let at = usize::from(after_current).min(rows.len());
            rows.insert(at, NewChatPickerRow::NoProject);
        }
        rows
    }

    fn new_chat_picker_initial_active(&self, cx: &App) -> Option<usize> {
        let rows = self.new_chat_picker_rows(cx);
        let current = self.new_chat_picker_current_space(cx);
        let target = rows.iter().position(|row| match (row, current.as_deref()) {
            (NewChatPickerRow::NoProject, None | Some(HOME_SPACE_ID)) => true,
            (NewChatPickerRow::Space { id, .. }, Some(current)) => id == current,
            _ => false,
        });
        target.or((!rows.is_empty()).then_some(0))
    }

    fn new_chat_picker_active(&mut self, event: &gpui::KeyDownEvent, cx: &mut Context<Self>) {
        if self.new_chat_picker.is_none() {
            return;
        }
        let key = popover::classify_key(
            event.keystroke.key.as_str(),
            event.keystroke.modifiers.platform,
            event.keystroke.modifiers.control,
        );
        match key {
            popover::MenuKey::Escape => self.close_new_chat_picker(cx),
            popover::MenuKey::Up | popover::MenuKey::Down => {
                let count = self.new_chat_picker_rows(cx).len();
                let delta = if key == popover::MenuKey::Up { -1 } else { 1 };
                if let Some(picker) = self.new_chat_picker.as_mut() {
                    picker.active = popover::menu_step(picker.active, count, delta);
                    if let Some(active) = picker.active {
                        picker.list_scroll.scroll_to_item(active);
                    }
                }
                cx.notify();
            }
            popover::MenuKey::Enter => self.pick_new_chat_active(cx),
            popover::MenuKey::Backspace => {
                // The empty query's Backspace steps back out of the palette;
                // a non-empty one is the input's own edit.
                let empty = self
                    .new_chat_picker
                    .as_ref()
                    .is_some_and(|picker| picker.search.read(cx).is_empty());
                if empty {
                    self.close_new_chat_picker(cx);
                }
            }
            popover::MenuKey::Other | popover::MenuKey::ModEnter => {}
        }
    }

    fn pick_new_chat_active(&mut self, cx: &mut Context<Self>) {
        let Some(active) = self
            .new_chat_picker
            .as_ref()
            .and_then(|picker| picker.active)
        else {
            return;
        };
        let Some(row) = self.new_chat_picker_rows(cx).get(active).cloned() else {
            return;
        };
        self.pick_new_chat_row(row, cx);
    }

    fn pick_new_chat_row(&mut self, row: NewChatPickerRow, cx: &mut Context<Self>) {
        self.new_chat_picker = None;
        match row {
            NewChatPickerRow::Space { id, .. } => self.new_session_in_space(id, cx),
            NewChatPickerRow::NoProject => self.new_session_in_space(HOME_SPACE_ID.to_string(), cx),
        }
    }

    /// A numeric project chord (jump-session slot) while the palette is open.
    /// Returns whether the palette consumed it — always true while open, so a
    /// chord never switches sessions underneath the modal.
    pub(super) fn pick_new_chat_project_slot(
        &mut self,
        slot: usize,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.new_chat_picker.is_none() {
            return false;
        }
        let target = self
            .new_chat_picker_rows(cx)
            .into_iter()
            .find(|row| matches!(row, NewChatPickerRow::Space { slot: row_slot, .. } if *row_slot == slot));
        if let Some(row) = target {
            self.pick_new_chat_row(row, cx);
        }
        true
    }

    /// ⌘N inside the palette: open the project-less session.
    pub(super) fn pick_new_chat_no_project(&mut self, cx: &mut Context<Self>) -> bool {
        if self.new_chat_picker.is_none() {
            return false;
        }
        self.pick_new_chat_row(NewChatPickerRow::NoProject, cx);
        true
    }

    pub(super) fn render_new_chat_picker_overlay(
        &mut self,
        viewport: gpui::Size<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let theme = Theme::of(cx).clone();
        {
            let picker = self.new_chat_picker.as_mut()?;
            if std::mem::take(&mut picker.focus_pending) {
                let handle = picker.search.focus_handle(cx);
                window.focus(&handle, cx);
            }
        }
        let rows = self.new_chat_picker_rows(cx);
        let (search, active, focus, list_scroll) = {
            let picker = self.new_chat_picker.as_ref()?;
            (
                picker.search.clone(),
                picker.active,
                picker.focus.clone(),
                picker.list_scroll.clone(),
            )
        };
        let state = self.state.read(cx);
        let project = |id: &str| state.space_row(id).cloned();
        let jump_combos: Vec<String> = (0..rows.len())
            .map(|slot| {
                let combo = self.settings.keymap.get(ShortcutId::JumpSession(slot));
                if combo.is_empty() {
                    String::new()
                } else {
                    badge_combo(combo)
                }
            })
            .collect();
        let new_chat_combo = badge_combo(self.settings.keymap.get(ShortcutId::NewSession));
        let query_empty = search.read(cx).text().trim().is_empty();
        let card_radius = 14.0;
        let hairline = crate::theme::hairline(0.06);

        let back = div()
            .id("new-chat-picker-back")
            .debug_selector(|| "new-chat-picker-back".into())
            .size(px(26.0))
            .flex_none()
            .rounded(px(6.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .text_color(theme.text_muted)
            .hover(|el| el.bg(crate::theme::ink(0.06)).text_color(theme.text))
            .on_click(cx.listener(|this, _, _, cx| this.close_new_chat_picker(cx)))
            .child(icon(icons::ALT_ARROW_LEFT).size(px(15.0)));
        let header = div()
            .h(px(46.0))
            .flex_none()
            .rounded_t(px(card_radius))
            .pl(px(10.0))
            .pr(px(12.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .bg(popover::band())
            .border_b_1()
            .border_color(hairline)
            .child(back)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(crate::typography::ui_rems(14.0))
                    .child(search.clone().into_any_element()),
            );

        let heading = div()
            .px(px(8.0))
            .pb(px(5.0))
            .pt(px(4.0))
            .text_size(crate::typography::ui_rems(11.0))
            .font_weight(gpui::FontWeight::MEDIUM)
            .text_color(theme.text_muted.opacity(0.6))
            .child(t!("pickers_dialogs.new_chat.projects_heading"));

        let mut list: Vec<AnyElement> = Vec::with_capacity(rows.len());
        for (ix, row) in rows.iter().enumerate() {
            let is_active = active == Some(ix);
            let row_el = match row {
                NewChatPickerRow::Space { id, slot } => {
                    let Some(space) = project(id) else {
                        continue;
                    };
                    let name = space.display_name().to_string();
                    let subtitle =
                        format!("{} · {}", t!("pickers_dialogs.new_chat.local"), space.path);
                    let target = row.clone();
                    let combo = jump_combos.get(*slot).cloned().unwrap_or_default();
                    popover::menu_row_nav(
                        &theme,
                        false,
                        is_active,
                        format!("new-chat-picker-row-{ix}"),
                    )
                    .when(is_active, |el| {
                        el.shadow(crate::theme::card_selected_shadows())
                    })
                    .id(("new-chat-picker-row", ix))
                    .debug_selector(move || format!("new-chat-picker-project-{ix}"))
                    .py(px(8.0))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.pick_new_chat_row(target.clone(), cx);
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(1.0))
                            .child(
                                div()
                                    .w_full()
                                    .truncate()
                                    .text_size(crate::typography::ui_rems(13.5))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child(SharedString::from(name)),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .truncate()
                                    .text_size(crate::typography::ui_rems(11.5))
                                    .text_color(theme.text_muted)
                                    .child(SharedString::from(subtitle)),
                            ),
                    )
                    .when(!combo.is_empty(), |el| {
                        el.child(
                            div()
                                .flex_none()
                                .text_size(crate::typography::ui_rems(11.0))
                                .font_family(theme.font_mono.clone())
                                .text_color(theme.text_muted.opacity(0.7))
                                .child(SharedString::from(combo)),
                        )
                    })
                }
                NewChatPickerRow::NoProject => {
                    let target = row.clone();
                    popover::menu_row_nav(
                        &theme,
                        false,
                        is_active,
                        format!("new-chat-picker-row-{ix}"),
                    )
                    .when(is_active, |el| {
                        el.shadow(crate::theme::card_selected_shadows())
                    })
                    .id(("new-chat-picker-row", ix))
                    .debug_selector(|| "new-chat-picker-no-project".into())
                    .py(px(8.0))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.pick_new_chat_row(target.clone(), cx);
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(crate::typography::ui_rems(13.5))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .child(t!("pickers_dialogs.space.no_project")),
                    )
                    .when(!new_chat_combo.is_empty(), |el| {
                        el.child(
                            div()
                                .flex_none()
                                .text_size(crate::typography::ui_rems(11.0))
                                .font_family(theme.font_mono.clone())
                                .text_color(theme.text_muted.opacity(0.7))
                                .child(SharedString::from(new_chat_combo.clone())),
                        )
                    })
                }
            };
            list.push(row_el.into_any_element());
        }

        let body: AnyElement = if list.is_empty() {
            div()
                .px(px(10.0))
                .py(px(14.0))
                .text_size(crate::typography::ui_rems(12.0))
                .text_color(theme.text_faint)
                .child(if query_empty {
                    t!("pickers_dialogs.space.no_projects")
                } else {
                    t!("pickers_dialogs.space.no_projects_match")
                })
                .into_any_element()
        } else {
            div()
                .id("new-chat-picker-list")
                .flex()
                .flex_col()
                .gap(px(2.0))
                .max_h(px(340.0))
                .overflow_y_scroll()
                .track_scroll(&list_scroll)
                .px(px(6.0))
                .pb(px(6.0))
                .child(heading)
                .children(list)
                .into_any_element()
        };

        let footer = div()
            .flex_none()
            .rounded_b(px(card_radius))
            .bg(popover::band())
            .border_t_1()
            .border_color(hairline)
            .px(px(12.0))
            .py(px(7.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(12.0))
            .child(super::spaces::palette_key_hint_pair(
                &theme,
                icons::ARROW_UP,
                icons::ARROW_DOWN,
                t!("pickers_dialogs.new_chat.hint_move"),
            ))
            .child(super::spaces::palette_key_hint_text(
                &theme,
                "enter",
                t!("pickers_dialogs.new_chat.hint_select"),
            ))
            .child(super::spaces::palette_key_hint_text(
                &theme,
                "backspace",
                t!("pickers_dialogs.new_chat.hint_back"),
            ))
            .child(super::spaces::palette_key_hint_text(
                &theme,
                "esc",
                t!("pickers_dialogs.new_chat.hint_close"),
            ));

        let card = popover::palette_card(&theme, px(640.0), card_radius)
            .id("new-chat-picker-palette")
            .track_focus(&focus)
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                this.new_chat_picker_active(event, cx)
            }))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.close_new_chat_picker(cx);
            }))
            .child(header)
            .child(body)
            .child(footer)
            .into_any_element();
        Some(popover::modal_glass(
            "new-chat-picker-dialog",
            viewport,
            card,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::UiSettings;
    use crate::state::EngineBootConfig;

    fn space(id: &str, name: &str, path: &str) -> holt_proto::Space {
        holt_proto::Space {
            id: id.into(),
            device_id: "device".into(),
            path: path.into(),
            name: Some(name.into()),
            git_detected: false,
            git_checked_at: None,
            checkout_id: None,
            created_at: chrono::Utc::now(),
        }
    }

    fn picker_shell(
        cx: &mut gpui::TestAppContext,
    ) -> (Entity<AppState>, Entity<Shell>, tempfile::TempDir) {
        cx.update(|cx| cx.set_global(Theme::default()));
        let dir = tempfile::tempdir().unwrap();
        cx.update(|cx| crate::settings::init(UiSettings::default(), dir.path(), cx));
        let state = cx.new(|_| {
            let mut state = AppState::new();
            state.spaces = vec![
                space(HOME_SPACE_ID, "Home", "/Users/me"),
                space("p1", "alpha", "/work/alpha"),
                space("p2", "beta", "/work/beta"),
                space("p3", "gamma", "/work/gamma"),
            ];
            state.selected_space = Some("p2".into());
            state
        });
        let shell = cx.new(|cx| {
            Shell::new(
                state.clone(),
                EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            )
        });
        (state, shell, dir)
    }

    /// The palette leads with the current project, puts "No project" right
    /// after it, and numbers the projects in displayed order.
    #[gpui::test]
    fn opens_on_the_current_project_with_no_project_beside_it(cx: &mut gpui::TestAppContext) {
        let (_, shell, _dir) = picker_shell(cx);
        shell.update(cx, |shell, cx| shell.open_new_session(cx));
        shell.read_with(cx, |shell, cx| {
            assert!(shell.new_chat_picker.is_some());
            let rows = shell.new_chat_picker_rows(cx);
            assert_eq!(
                rows,
                vec![
                    NewChatPickerRow::Space {
                        id: "p2".into(),
                        slot: 0
                    },
                    NewChatPickerRow::NoProject,
                    NewChatPickerRow::Space {
                        id: "p1".into(),
                        slot: 1
                    },
                    NewChatPickerRow::Space {
                        id: "p3".into(),
                        slot: 2
                    },
                ]
            );
            assert_eq!(shell.new_chat_picker.as_ref().unwrap().active, Some(0));
        });

        shell.update(cx, |shell, cx| {
            assert!(shell.pick_new_chat_project_slot(1, cx));
        });
        shell.read_with(cx, |shell, cx| {
            assert!(shell.new_chat_picker.is_none());
            assert_eq!(shell.state.read(cx).selected_space.as_deref(), Some("p1"));
            assert!(shell.state.read(cx).selected_chat.is_none());
        });
    }

    /// ⌘N inside the palette is its "No project" row, not a second palette.
    #[gpui::test]
    fn new_chord_while_open_picks_the_project_less_session(cx: &mut gpui::TestAppContext) {
        let (_, shell, _dir) = picker_shell(cx);
        shell.update(cx, |shell, cx| shell.open_new_session(cx));
        shell.update(cx, |shell, cx| {
            assert!(shell.pick_new_chat_no_project(cx));
        });
        shell.read_with(cx, |shell, cx| {
            assert!(shell.new_chat_picker.is_none());
            assert_eq!(
                shell.state.read(cx).selected_space.as_deref(),
                Some(HOME_SPACE_ID)
            );
        });
    }

    /// A closed palette leaves the numeric chords to session navigation.
    #[gpui::test]
    fn numeric_chords_pass_through_when_the_palette_is_closed(cx: &mut gpui::TestAppContext) {
        let (state, shell, _dir) = picker_shell(cx);
        shell.update(cx, |shell, cx| {
            assert!(!shell.pick_new_chat_project_slot(0, cx));
        });
        assert_eq!(
            state.read_with(cx, |state, _| state.selected_space.clone()),
            Some("p2".into())
        );
    }

    struct PickerHarness {
        shell: Entity<Shell>,
        _observe: Subscription,
    }

    impl Render for PickerHarness {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let overlays = self.shell.update(cx, |shell, cx| {
                shell
                    .render_new_chat_picker_overlay(window.viewport_size(), window, cx)
                    .into_iter()
                    .collect::<Vec<_>>()
            });
            div().size_full().children(overlays)
        }
    }

    /// The real render path mounts the palette with the current project first,
    /// the dashed "No project" row beside it, and the footer legend.
    #[gpui::test]
    fn palette_renders_projects_and_its_no_project_row(cx: &mut gpui::TestAppContext) {
        let (_, shell, _dir) = picker_shell(cx);
        let (_, cx) = cx.add_window_view(|_window, cx| {
            let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
            shell.update(cx, |shell, cx| shell.open_new_session(cx));
            PickerHarness {
                shell: shell.clone(),
                _observe,
            }
        });
        cx.run_until_parked();

        assert!(cx.debug_bounds("new-chat-picker-back").is_some());
        assert!(cx.debug_bounds("new-chat-picker-project-0").is_some());
        assert!(cx.debug_bounds("new-chat-picker-project-3").is_some());
        assert!(cx.debug_bounds("new-chat-picker-project-4").is_none());
        assert!(cx.debug_bounds("new-chat-picker-no-project").is_some());
    }
}
