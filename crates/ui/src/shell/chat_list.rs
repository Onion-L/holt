//! The sidebar's session list: chat rows, resort glide, settings nav, and the
//! chat context menu. Child module of `shell` so it renders straight off
//! `Shell`'s private state.

use super::*;
use crate::i18n::t;

/// Sidebar resort glide: 260ms
/// `cubic-bezier(0.22,1,0.36,1)` per-row translate, the View Transitions
/// equivalent.
pub const RESORT: MotionSpec = MotionSpec::new(260, motion::EASE_RESORT);

/// FLIP diff for a keyed list: given the previously rendered order and the new
/// order (key + row height), return each surviving key's paint-only start
/// offset `old_y - new_y` (only keys whose position actually moved). `gap` is
/// the flex gap between rows. Pure — drives the sidebar resort glide.
pub fn resort_offsets(
    old: &[(String, f32)],
    new: &[(String, f32)],
    gap: f32,
) -> std::collections::HashMap<String, f32> {
    let mut old_y = std::collections::HashMap::new();
    let mut y = 0.0_f32;
    for (key, height) in old {
        old_y.insert(key.as_str(), y);
        y += height + gap;
    }
    let mut offsets = std::collections::HashMap::new();
    let mut y = 0.0_f32;
    for (key, height) in new {
        if let Some(prev) = old_y.get(key.as_str()) {
            let dy = prev - y;
            if dy.abs() > 0.5 {
                offsets.insert(key.clone(), dy);
            }
        }
        y += height + gap;
    }
    offsets
}

/// The dragged session-row payload (sidebar manual reorder).
pub(super) struct ChatRowDrag {
    chat_id: String,
    title: SharedString,
}

/// One rendered session row's place in the sidebar, for the drag's hit testing.
/// `top` is the row's top in the list's content coordinates; the group's span
/// is the visible section around it (a project's header included), so a
/// pointer in another project is outside every row's span.
#[derive(Clone)]
pub(super) struct SidebarDragRow {
    pub chat_id: String,
    pub top: f32,
    pub group: Option<String>,
    pub group_top: f32,
    pub group_bottom: f32,
}

pub(super) type SidebarDragGeometry = std::rc::Rc<Vec<SidebarDragRow>>;

pub(super) struct SidebarRowDragState {
    chat_id: String,
    /// Insertion slot within the dragged row's OWN group (`0..=rows`) —
    /// reordering is a within-group move by contract.
    slot: Option<usize>,
    /// Last drag-move position: the edge autoscroll re-reads it each tick,
    /// since a pointer held still at the edge sends no further moves.
    pointer: Point<Pixels>,
    /// Pending edge-autoscroll tick; dropped (cancelled) with the drag.
    scroll_task: Option<Task<()>>,
}

/// Ghost card following the pointer while a session row drags. It is the
/// row's own width and height, so the point the user grabbed stays under the
/// pointer instead of the card hanging off it.
struct ChatRowGhost {
    title: SharedString,
    width: f32,
    height: f32,
}

impl Render for ChatRowGhost {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx);
        div()
            .h(px(self.height))
            .w(px(self.width))
            .px(px(Theme::SPACE_SM))
            .flex()
            .items_center()
            .rounded(px(8.0))
            .bg(theme.surface_raised)
            .border_1()
            .border_color(theme.border_strong)
            .text_size(crate::typography::ui_rems(13.0))
            .text_color(theme.text)
            .opacity(0.9)
            .child(div().truncate().child(self.title.clone()))
    }
}

/// Top padding above the first sidebar row; drop math measures from below it.
pub(super) const SIDEBAR_LIST_TOP_INSET: f32 = 4.0;

/// Insertion slot (`0..=heights.len()`) for a pointer `y` px below the list's
/// first row: the first row whose midpoint sits below the pointer.
pub fn row_drop_slot(heights: &[f32], gap: f32, y: f32) -> usize {
    let mut top = 0.0;
    for (ix, height) in heights.iter().enumerate() {
        if y < top + height / 2.0 {
            return ix;
        }
        top += height + gap;
    }
    heights.len()
}

/// A rendered row's group key (`None` = the pinned flat section).
fn drag_group_of(geometry: &[SidebarDragRow], chat_id: &str) -> Option<String> {
    geometry
        .iter()
        .find(|row| row.chat_id == chat_id)
        .and_then(|row| row.group.clone())
}

/// The insertion slot for a row drag at content `y` — within the dragged
/// row's own group only, and only while `y` is inside that group's visible
/// section. `None` means the line hides and a release moves nothing, so
/// pointing into another project never reads as a drop there.
pub(super) fn sidebar_drop_slot(
    geometry: &[SidebarDragRow],
    chat_id: &str,
    y: f32,
    row_height: f32,
) -> Option<usize> {
    let dragged = geometry.iter().find(|row| row.chat_id == chat_id)?;
    // A pointer past the list's own first or last group still means the top
    // or the bottom; past any group in between it means nothing.
    let mut groups: Vec<Option<&str>> = Vec::new();
    for row in geometry {
        if groups.last() != Some(&row.group.as_deref()) {
            groups.push(row.group.as_deref());
        }
    }
    let at = groups
        .iter()
        .position(|group| *group == dragged.group.as_deref())?;
    if y < dragged.group_top && at > 0 {
        return None;
    }
    if y > dragged.group_bottom && at + 1 < groups.len() {
        return None;
    }
    let group_rows: Vec<&SidebarDragRow> = geometry
        .iter()
        .filter(|row| row.group.as_deref() == dragged.group.as_deref())
        .collect();
    let first = *group_rows.first()?;
    let heights = vec![row_height; group_rows.len()];
    let local = y - first.top;
    Some(row_drop_slot(&heights, SIDEBAR_LIST_GAP, local).min(group_rows.len()))
}

/// The insertion line's y in the inner column for `slot`, or `None` when the
/// move would leave the row where it is. The geometry counts from the
/// scroller's content top (its top inset included); the line lives in the
/// inner column below that padding.
fn sidebar_drop_line_y(
    geometry: &[SidebarDragRow],
    chat_id: &str,
    slot: usize,
    row_height: f32,
) -> Option<f32> {
    let group = drag_group_of(geometry, chat_id);
    let group_rows: Vec<&SidebarDragRow> = geometry
        .iter()
        .filter(|row| row.group.as_deref() == group.as_deref())
        .collect();
    let from = group_rows.iter().position(|row| row.chat_id == chat_id)?;
    if slot == from || slot == from + 1 {
        return None;
    }
    let y = if slot < group_rows.len() {
        group_rows[slot].top
    } else {
        group_rows.last()?.top + row_height
    };
    Some(y - SIDEBAR_LIST_TOP_INSET - 1.0)
}

/// Move `chat_id` within its own group of the every-space manual `order`.
/// `group` contains every row in the group's current display order, including
/// rows behind a disclosure. Missing ids are appended before the move. Other
/// groups' ids stay where they were.
/// `None` when the drop leaves the row where it was.
pub fn reorder_sidebar_group(
    mut order: Vec<String>,
    group: &[String],
    chat_id: &str,
    slot: usize,
) -> Option<Vec<String>> {
    for id in group {
        if !order.iter().any(|ranked| ranked == id) {
            order.push(id.clone());
        }
    }
    reorder_manual(order, group.to_vec(), chat_id, slot)
}

/// Move `chat_id` to insertion `slot` of the on-screen `visible` list and
/// write the result into `order` — the every-space list the manual sort is
/// stored against. Under a space filter `order` also holds other spaces'
/// chats, so the move anchors on the dragged row's new on-screen neighbour.
/// `None` when the drop leaves the row where it was.
pub fn reorder_manual(
    mut order: Vec<String>,
    mut visible: Vec<String>,
    chat_id: &str,
    slot: usize,
) -> Option<Vec<String>> {
    let from = visible.iter().position(|id| id == chat_id)?;
    if slot == from || slot == from + 1 {
        return None;
    }
    let id = visible.remove(from);
    let to = if slot > from { slot - 1 } else { slot };
    visible.insert(to, id.clone());
    order.retain(|other| *other != id);
    let position = |anchor: &String| order.iter().position(|other| other == anchor);
    let at = match to.checked_sub(1) {
        Some(prev) => position(&visible[prev]).map(|ix| ix + 1),
        None => visible.get(1).and_then(position),
    }
    .unwrap_or(0);
    order.insert(at, id);
    Some(order)
}

/// Height changes do not constitute a list reorder. In particular, sidebar
/// disclosures animate their own height and must not also trigger FLIP offsets
/// on every following keyed section.
fn sidebar_key_order_changed(old: &[(String, f32)], new: &[(String, f32)]) -> bool {
    old.len() != new.len()
        || old
            .iter()
            .zip(new)
            .any(|((old_key, _), (new_key, _))| old_key != new_key)
}

/// The right cluster's fixed height — the pin/archive buttons' own size; the
/// jump chip rides in the same slot so holding the modifier never reflows
/// the rows.
pub(super) const CHAT_ROW_CLUSTER_HEIGHT: f32 = 18.0;
pub(super) const CHAT_ROW_ACTION_GAP: f32 = 4.0;

/// Exact project-row height: one centered single-line row — the 18px
/// identity/action cluster bounds it, with 8px of air above and below. The
/// FLIP resort and drop math measure from this constant; keeping it beside
/// the renderer's metrics prevents drift between the two.
pub(super) const CHAT_ROW_HEIGHT: f32 = CHAT_ROW_CLUSTER_HEIGHT + 16.0;

/// Detailed rows add a project/status line and use a tighter vertical inset.
pub(super) const DETAILED_CHAT_ROW_HEIGHT: f32 = CHAT_ROW_CLUSTER_HEIGHT + 14.0 + 10.0;

/// The hover card behind a session row: the title and space name again, then
/// the folder path and branch.
struct SessionRowCard {
    title: SharedString,
    space_name: SharedString,
    /// The glyph beside the space name (dashed for the Home space).
    space_icon: &'static str,
    path: Option<String>,
    branch: Option<SharedString>,
}

impl SessionRowCard {
    fn render(&self, theme: &Theme) -> gpui::Div {
        let muted = theme.text_muted;
        div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .px(px(10.0))
            .py(px(8.0))
            .max_w(px(280.0))
            .rounded(px(10.0))
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.surface_raised)
            .shadow_md()
            .child(
                div()
                    .max_w_full()
                    .truncate()
                    .text_size(crate::typography::ui_rems(13.0))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme.text)
                    .child(self.title.clone()),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .max_w_full()
                    .child(
                        icon(self.space_icon)
                            .size(px(13.0))
                            .flex_none()
                            .text_color(muted),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(crate::typography::ui_rems(12.0))
                            .text_color(muted)
                            .child(self.space_name.clone()),
                    ),
            )
            .when_some(self.path.clone(), |el, path| {
                // Indented to the name's text edge — no second folder glyph.
                el.child(
                    div()
                        .pl(px(19.0))
                        .max_w_full()
                        .truncate()
                        .text_size(crate::typography::ui_rems(11.0))
                        .text_color(muted.opacity(0.7))
                        .child(SharedString::from(path)),
                )
            })
            .when_some(self.branch.clone(), |el, branch| {
                el.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .max_w_full()
                        .child(
                            icon(icons::GIT_BRANCH)
                                .size(px(13.0))
                                .flex_none()
                                .text_color(muted.opacity(0.7)),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(crate::typography::ui_rems(11.0))
                                .text_color(muted.opacity(0.7))
                                .child(branch),
                        ),
                )
            })
    }
}

const SESSION_ROW_CARD_DELAY: std::time::Duration = std::time::Duration::from_millis(500);
const SESSION_ROW_CARD_GAP: f32 = 8.0;

/// Hover intent and the delayed card's visibility. The generation makes a
/// timer from an earlier row (or an earlier pass over the same row) a no-op.
#[derive(Default)]
pub(super) struct SessionRowHover {
    chat_id: Option<String>,
    generation: u64,
    visible: bool,
}

impl SessionRowHover {
    fn enter(&mut self, chat_id: String) -> Option<u64> {
        if self.chat_id.as_deref() == Some(chat_id.as_str()) {
            return None;
        }
        self.generation = self.generation.wrapping_add(1);
        self.chat_id = Some(chat_id);
        self.visible = false;
        Some(self.generation)
    }

    fn leave(&mut self, chat_id: &str) -> bool {
        if self.chat_id.as_deref() != Some(chat_id) {
            return false;
        }
        self.generation = self.generation.wrapping_add(1);
        self.chat_id = None;
        self.visible = false;
        true
    }

    fn show(&mut self, chat_id: &str, generation: u64) -> bool {
        if self.generation != generation || self.chat_id.as_deref() != Some(chat_id) || self.visible
        {
            return false;
        }
        self.visible = true;
        true
    }

    fn is_visible(&self, chat_id: &str) -> bool {
        self.visible && self.chat_id.as_deref() == Some(chat_id)
    }
}

/// The card's origin is the row's top-right corner, never the pointer. The
/// zero-size wrapper pins that origin; `deferred` lets the card escape the
/// sidebar's scroll clip.
fn session_row_card_layer(card: SessionRowCard, theme: &Theme) -> AnyElement {
    div()
        .absolute()
        .top_0()
        .right_0()
        .size_0()
        .child(
            gpui::deferred(
                gpui::anchored()
                    .anchor(gpui::Anchor::TopLeft)
                    .snap_to_window_with_margin(px(8.0))
                    .child(crate::layer::glass_layer(
                        div()
                            .debug_selector(|| "session-row-card".to_string())
                            .pl(px(SESSION_ROW_CARD_GAP))
                            .child(card.render(theme)),
                    )),
            )
            .priority(1),
        )
        .into_any_element()
}

/// The settings nav row's display name, projected onto this group's catalog
/// keys by section identity — the enum's own `label` stays the English
/// identity string (element ids and other surfaces read it).
fn settings_nav_label(section: SettingsSection) -> std::borrow::Cow<'static, str> {
    match section {
        SettingsSection::Providers => t!("sidebar_spaces.settings_nav.providers"),
        SettingsSection::Appearance => t!("sidebar_spaces.settings_nav.appearance"),
        SettingsSection::Shortcuts => t!("sidebar_spaces.settings_nav.shortcuts"),
        SettingsSection::Skills => t!("sidebar_spaces.settings_nav.skills"),
        SettingsSection::Mcp => t!("sidebar_spaces.settings_nav.mcp"),
        SettingsSection::General => t!("sidebar_spaces.settings_nav.general"),
        SettingsSection::Archived => t!("sidebar_spaces.settings_nav.archived"),
    }
}

/// Flex gap between sidebar list items.
pub(super) const SIDEBAR_LIST_GAP: f32 = 2.0;

/// The sidebar column's pinned bottom row — the chat list's Settings and the
/// settings nav's Back share one cloth (height, insets, hover) so the two
/// bottom rows never drift apart. The reference geometry is the Back row
/// (py 6, 12px bottom inset).
pub(super) fn sidebar_bottom_row(
    id: &'static str,
    icon_path: &'static str,
    label: SharedString,
    theme: &Theme,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .debug_selector(move || id.to_string())
        .mx(px(Theme::SPACE_SM))
        .mb(px(12.0))
        .flex_none()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .rounded(px(8.0))
        .px(px(Theme::SPACE_SM))
        .py(px(6.0))
        .text_size(crate::typography::ui_rems(13.0))
        .text_color(theme.text_muted)
        .cursor_pointer()
        .hover(|s| s.bg(theme.glass_hover()).text_color(theme.text))
        .child(
            icon(icon_path)
                .size(px(16.0))
                .flex_none()
                .text_color(theme.text_muted),
        )
        .child(label)
}

// ---- the sidebar's "..." nav menu (Scheduled / Chat manager / Usage) ----

/// The sidebar's nav menu (Scheduled / Chat manager / Usage), `Some` while
/// open.
///
/// Key bindings dispatch BEFORE the card's `on_key_down` (gpui runs a matched
/// binding first), so ⌘⇧R/⌘⇧M navigate with the card still focused and unable
/// to intercept — every route-changing entry (`open_settings`, `open_chat`,
/// `open_new_session`, `apply_nav`) closes the menu itself.
pub(super) struct NavMenu {
    /// Keyboard highlight within [`NAV_MENU_ROWS`] — `None` until ↑↓ is
    /// pressed, so no row wears a wash on open without a hover.
    active: Option<usize>,
    /// Tracked on the card — the keyboard dispatch path while it holds focus.
    focus: gpui::FocusHandle,
}

/// One row of the nav menu, in draw order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NavMenuRow {
    Scheduled,
    ChatManager,
    Usage,
}

const NAV_MENU_ROWS: [NavMenuRow; 3] = [
    NavMenuRow::Scheduled,
    NavMenuRow::ChatManager,
    NavMenuRow::Usage,
];

impl NavMenuRow {
    fn label(self) -> std::borrow::Cow<'static, str> {
        match self {
            NavMenuRow::Scheduled => t!("shell_chrome.nav_menu.scheduled"),
            NavMenuRow::ChatManager => t!("shell_chrome.nav_menu.chat_manager"),
            NavMenuRow::Usage => t!("shell_chrome.settings_section.usage"),
        }
    }

    fn icon(self) -> &'static str {
        match self {
            NavMenuRow::Scheduled => icons::CLOCK_CIRCLE,
            NavMenuRow::ChatManager => icons::INBOX,
            NavMenuRow::Usage => icons::CHART_COLUMN,
        }
    }
}

/// Provider/title geometry for the active multi-line cards: identity close
/// on the standard 8px rhythm.
pub(super) const SIDEBAR_ACTIVE_HARNESS_ICON_SIZE: f32 = 13.0;
pub(super) const SIDEBAR_ACTIVE_HARNESS_TITLE_GAP: f32 = Theme::SPACE_SM;

/// Session rows indent their content one beat past their space header's
/// folder glyph (reference layout). Nested project rows also inset the
/// hover/selected wash so the tree guide sits outside it, to the left.
const SIDEBAR_ROW_GROUP_INDENT: f32 = 20.0;
/// Guide midline is the folder centre (`SPACE_SM + 8`). Each branch turns
/// through a 10px radius and continues 8px, and the wash starts just past
/// that tail.
pub(super) const SIDEBAR_NESTED_ROW_WASH_INSET: f32 = Theme::SPACE_SM + 8.0 + 18.0 + 2.0;

impl Shell {
    pub(super) fn render_sidebar(&mut self, cx: &mut Context<Self>) -> AnyElement {
        // The sidebar is part of the resolved theme. A second fixed-Holt
        // palette here made imported families look split in half and froze
        // activity/glyph personality independently of the selected variant.
        let theme = Theme::of(cx).clone();
        let inner: AnyElement = match self.route {
            Route::Settings(section) => self.render_settings_nav(section, &theme, cx),
            // The Chat manager keeps the session sidebar — it manages what
            // that sidebar lists.
            Route::Chat | Route::ChatManager | Route::Scheduled | Route::Usage => {
                self.render_chat_sidebar(&theme, cx)
            }
        };
        let target = self.sidebar_target();
        // Transparent — the sidebar sits directly on the frost shell; the main
        // card's own border provides the separation. The content row spans the
        // full window height where the titlebar overlays it (macOS/Linux), so
        // the column pads itself below the chrome; Windows draws a dedicated
        // strip in normal flow and needs no inset.
        self.pane_container(
            self.sidebar_tween,
            target,
            div()
                .h_full()
                .pt(px(Theme::chrome_top_inset()))
                .child(inner)
                .into_any_element(),
        )
    }

    /// Settings-mode sidebar (holt settings-sidebar.tsx): window-control
    /// strip, "Settings" heading, icon section rows styled like session rows,
    /// and a Back row pinned to the bottom.
    pub(super) fn render_settings_nav(
        &mut self,
        section: SettingsSection,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let section_icon = |item: SettingsSection| match item {
            SettingsSection::Providers => icons::KEY_MINIMALISTIC,
            SettingsSection::Appearance => icons::TUNING,
            SettingsSection::Shortcuts => icons::KEYBOARD,
            SettingsSection::Skills => icons::WIDGET,
            SettingsSection::Mcp => icons::CUBE,
            SettingsSection::General => icons::SETTINGS_MINIMALISTIC,
            SettingsSection::Archived => icons::ARCHIVE_MINIMALISTIC,
        };
        // Match the user's dragged sidebar width — the pane container clips to
        // it, so a hardcoded default here left hover washes stopping short of
        // the sidebar's right edge (user-reported).
        div()
            .w(px(self.settings.sidebar_width))
            .h_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_1()
                    .px(px(Theme::SPACE_SM))
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .px(px(Theme::SPACE_SM))
                            .pt(px(12.0))
                            .pb(px(4.0))
                            .text_size(crate::typography::ui_rems(11.0))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text_muted.opacity(0.6))
                            .child(t!("sidebar_spaces.sidebar.settings")),
                    )
                    .child(div().flex().flex_col().gap(px(2.0)).children(
                        SettingsSection::ALL.into_iter().map(|item| {
                            let selected = item == section;
                            div()
                                .id(SharedString::from(format!("settings-nav-{}", item.slug())))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .rounded(px(8.0))
                                .px(px(Theme::SPACE_SM))
                                .py(px(6.0))
                                .text_size(crate::typography::ui_rems(13.0))
                                .when(selected, |el| {
                                    // Same tokens as the main sidebar's session
                                    // rows — the two sidebars must feel alike.
                                    el.bg(crate::theme::glass_selected_bg())
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                })
                                .text_color(if selected {
                                    theme.text
                                } else {
                                    theme.text_muted
                                })
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.glass_hover()).text_color(theme.text))
                                .on_click(
                                    cx.listener(move |this, _, _, cx| this.open_settings(item, cx)),
                                )
                                .child(
                                    icon(section_icon(item))
                                        .size(px(16.0))
                                        .text_color(theme.text_muted),
                                )
                                .child(settings_nav_label(item))
                        }),
                    )),
            )
            // Back pinned to the bottom (holt settings-sidebar.tsx) — the
            // same shared bottom-row cloth as the chat list's Settings row.
            .child(
                sidebar_bottom_row(
                    "settings-back",
                    // AltArrowLeft chevron (holt settings-sidebar.tsx),
                    // not the straight history arrow.
                    icons::ALT_ARROW_LEFT,
                    t!("sidebar_spaces.sidebar.back").into(),
                    theme,
                )
                .mt(px(Theme::SPACE_SM))
                .on_click(cx.listener(|this, _, _, cx| this.close_settings(cx))),
            )
            .into_any_element()
    }

    fn on_session_row_hover(&mut self, chat_id: String, hovered: bool, cx: &mut Context<Self>) {
        if !hovered {
            if self.session_row_hover.leave(&chat_id) {
                cx.notify();
            }
            return;
        }
        let Some(generation) = self.session_row_hover.enter(chat_id.clone()) else {
            return;
        };
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SESSION_ROW_CARD_DELAY).await;
            this.update(cx, |this, cx| {
                if this.session_row_hover.show(&chat_id, generation) {
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    // ---- the sidebar's "..." nav menu ----

    /// Open the nav menu. No row is highlighted on open — the keyboard cursor
    /// appears with the first ↑↓ (the current page's row carries the standing
    /// selected wash instead).
    pub(super) fn open_nav_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let focus = cx.focus_handle();
        self.nav_menu.open(NavMenu {
            active: None,
            focus: focus.clone(),
        });
        window.focus(&focus, cx);
        cx.notify();
    }

    /// Close the nav menu through the exit animation (no-op when it isn't
    /// open).
    pub(super) fn close_nav_menu(&mut self, cx: &mut Context<Self>) {
        if self.nav_menu.begin_close() {
            popover::reap_popup(cx, |shell: &mut Self| &mut shell.nav_menu);
            cx.notify();
        }
    }

    fn activate_nav_menu_row(&mut self, row: NavMenuRow, cx: &mut Context<Self>) {
        eprintln!("DBG activate row={row:?}");
        self.close_nav_menu(cx);
        match row {
            // Re-entering the page already showing must not push a duplicate
            // history entry (the old clock button was a no-op there).
            NavMenuRow::Scheduled => {
                if !matches!(self.route, Route::Scheduled) {
                    self.open_scheduled(cx);
                }
            }
            // The manager toggles: picking it on its own page walks back
            // (the ⌘⇧M behavior).
            NavMenuRow::ChatManager => self.open_chat_manager(cx),
            NavMenuRow::Usage => {
                if !matches!(self.route, Route::Usage) {
                    self.open_usage(cx);
                }
            }
        }
    }

    /// Card keys: ↑↓ navigate, ⏎ opens the highlighted page, esc closes.
    fn nav_menu_key(&mut self, event: &gpui::KeyDownEvent, cx: &mut Context<Self>) {
        // The card stays mounted (and focused) through its exit animation —
        // keys must not drive a dying card.
        if !self.nav_menu.is_open() {
            return;
        }
        let key = popover::classify_key(
            event.keystroke.key.as_str(),
            event.keystroke.modifiers.platform,
            event.keystroke.modifiers.control,
        );
        match key {
            popover::MenuKey::Escape => self.close_nav_menu(cx),
            popover::MenuKey::Up | popover::MenuKey::Down => {
                let delta = if key == popover::MenuKey::Up { -1 } else { 1 };
                if let Some(menu) = self.nav_menu.open_mut() {
                    menu.active = popover::menu_step(menu.active, NAV_MENU_ROWS.len(), delta);
                }
                cx.notify();
            }
            popover::MenuKey::Enter | popover::MenuKey::ModEnter => {
                let row = self
                    .nav_menu
                    .get()
                    .and_then(|menu| menu.active)
                    .map(|active| NAV_MENU_ROWS[active]);
                if let Some(row) = row {
                    self.activate_nav_menu_row(row, cx);
                }
            }
            popover::MenuKey::Backspace | popover::MenuKey::Other => {}
        }
    }

    /// The nav menu's "..." trigger in the sidebar's Settings row. A Routine
    /// run in flight still shows on the trigger — amber while one waits on
    /// the user, the busy colour while one runs. The card opens UPWARD: the
    /// trigger sits on the column's bottom edge.
    pub(super) fn render_nav_menu_trigger(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let open = self.nav_menu.is_open();
        let live = {
            let state = self.state.read(cx);
            let outcomes = || {
                state
                    .routines
                    .iter()
                    .filter_map(|view| crate::scheduled::live_run(&view.routine))
                    .map(|run| run.outcome)
            };
            if outcomes().any(|outcome| outcome == holt_proto::RunOutcome::Waiting) {
                Some(theme.warning)
            } else if outcomes().next().is_some() {
                Some(theme.busy)
            } else {
                None
            }
        };
        let fade_key = "sidebar-nav-menu";
        let mut trigger = div()
            .id("sidebar-nav-menu")
            .debug_selector(|| "sidebar-nav-menu".into())
            .size(px(24.0))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(6.0))
            .cursor_pointer()
            .text_color(theme.text_muted)
            .bg(if open {
                theme.glass_hover()
            } else {
                motion::hover_blend(
                    fade_key,
                    theme.glass_hover().opacity(0.0),
                    theme.glass_hover(),
                )
            })
            .on_hover(motion::hover_listener(fade_key))
            .occlude()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, _| {
                    window.prevent_default();
                    this.nav_menu.note_trigger_press();
                }),
            )
            .on_click(cx.listener(|this, _, window, cx| {
                cx.stop_propagation();
                // A press that found the menu open closes it (the card's
                // mouse-down-out already began the close) — never reopen.
                if this.nav_menu.take_press_was_open() {
                    this.close_nav_menu(cx);
                } else {
                    this.open_nav_menu(window, cx);
                }
            }))
            .child(
                icon(icons::MENU_DOTS)
                    .size(px(16.0))
                    .text_color(theme.text_muted),
            );

        if self.nav_menu.get().is_some() {
            let closing = self.nav_menu.closing_since();
            let card = self.render_nav_menu_card(theme, cx);
            trigger = trigger.relative().child(popover::anchored_menu_below_gap(
                "nav-menu-card",
                card,
                closing,
                8.0,
            ));
        }

        div()
            .flex_none()
            .relative()
            .child(trigger)
            .when_some(live, |el, color| {
                el.child(
                    div()
                        .debug_selector(|| "sidebar-nav-live".into())
                        .absolute()
                        .top(px(3.0))
                        .right(px(3.0))
                        .size(px(5.0))
                        .rounded_full()
                        .bg(color),
                )
            })
            .into_any_element()
    }

    /// The nav-menu card: one row per destination, the current page washed.
    fn render_nav_menu_card(&mut self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let Some((active, focus)) = self
            .nav_menu
            .get()
            .map(|menu| (menu.active, menu.focus.clone()))
        else {
            return div().into_any_element();
        };
        let rows = NAV_MENU_ROWS.into_iter().enumerate().map(|(ix, row)| {
            let selected = match row {
                NavMenuRow::Scheduled => matches!(self.route, Route::Scheduled),
                NavMenuRow::ChatManager => matches!(self.route, Route::ChatManager),
                NavMenuRow::Usage => matches!(self.route, Route::Usage),
            };
            popover::menu_row_nav(
                theme,
                selected,
                active == Some(ix),
                format!("nav-menu-row-{ix}"),
            )
            .id(("nav-menu-row", ix))
            .debug_selector(move || format!("nav-menu-row-{ix}"))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.activate_nav_menu_row(row, cx);
            }))
            .child(
                icon(row.icon())
                    .size(px(15.0))
                    .flex_none()
                    .text_color(theme.text_muted.opacity(0.8)),
            )
            .child(div().flex_1().min_w_0().truncate().child(row.label()))
            .into_any_element()
        });

        popover::popover_card(theme)
            .w(px(200.0))
            .track_focus(&focus)
            .on_key_down(
                cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| this.nav_menu_key(event, cx)),
            )
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.close_nav_menu(cx);
            }))
            .child(div().flex().flex_col().gap(px(2.0)).children(rows))
            .into_any_element()
    }

    pub(super) fn sidebar_row_height(&self) -> f32 {
        if matches!(
            self.settings.sidebar_organization,
            SidebarOrganization::ByTimeline | SidebarOrganization::ByAttention
        ) {
            DETAILED_CHAT_ROW_HEIGHT
        } else {
            CHAT_ROW_HEIGHT
        }
    }

    /// One session row: provider mark, title, then routine marker, PR badge,
    /// pin/archive quick actions, and time. Timeline and Attention rows add a
    /// project or status line above the title. Attention rows use colored status
    /// dots; the other views keep the working spinner. Hover reveals the quick
    /// actions and, after a delay, the identity card anchored to the row's right
    /// edge. Click selects; right-click opens the context menu.
    #[expect(clippy::too_many_arguments)]
    pub(super) fn render_chat_row(
        &self,
        id: String,
        title: SharedString,
        time_ago: SharedString,
        space_name: SharedString,
        space_icon: &'static str,
        space_path: Option<String>,
        branch: Option<SharedString>,
        change_request: Option<holt_proto::ChangeRequestSummary>,
        provider: Option<holt_proto::ProviderId>,
        status: holt_proto::ChatIndicator,
        selected: bool,
        pinned: bool,
        // This row's jump combo while the hint overlay is up. It takes the
        // right cluster outright — above hover and above the time — so all
        // nine chips appear together instead of leaving a hole on whichever
        // row is busy or under the pointer.
        jump_label: Option<SharedString>,
        // A Routine's folded run row: its run count (the row is the latest).
        routine_runs: Option<usize>,
        organization: SidebarOrganization,
        nested: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let timeline = organization == SidebarOrganization::ByTimeline;
        let attention = organization == SidebarOrganization::ByAttention;
        let detailed = timeline || attention;
        let nested = nested && !detailed;
        // The ghost is the row itself, lifted: the row's full width keeps the
        // grab point under the pointer across the sidebar.
        let ghost_width = (self.settings.sidebar_width - 2.0 * Theme::SPACE_SM).max(120.0);
        let ghost_height = self.sidebar_row_height();
        // Activity, not position: the leading slot's mark animates while the
        // session runs. Send-truth overrides: a send unadopted past the
        // grace window is FAILED (explicit, with the transcript's retry
        // affordance); a send whose delivery path is degraded is QUEUED, not
        // Working — the loader doesn't fake progress.
        let (queued, undelivered) = {
            let now = Utc::now();
            let state = self.state.read(cx);
            (
                state.send_queued(&id, now),
                state.send_undelivered(&id, now),
            )
        };
        let queued = queued && !undelivered;
        let working = status == holt_proto::ChatIndicator::Working && !queued && !undelivered;
        let attention_status: Option<(SharedString, gpui::Hsla)> = if attention
            && super::spaces::AttentionBucket::of(status)
                == super::spaces::AttentionBucket::NeedsAttention
        {
            if undelivered {
                Some((
                    t!("sidebar_spaces.sidebar.status.failed").into(),
                    theme.danger,
                ))
            } else if queued {
                Some((
                    t!("sidebar_spaces.sidebar.status.queued").into(),
                    theme.warning,
                ))
            } else {
                match status {
                    holt_proto::ChatIndicator::Working => Some((
                        t!("sidebar_spaces.sidebar.status.working").into(),
                        theme.busy,
                    )),
                    holt_proto::ChatIndicator::AwaitingInput => Some((
                        t!("sidebar_spaces.sidebar.status.input").into(),
                        theme.warning,
                    )),
                    holt_proto::ChatIndicator::Errored => Some((
                        t!("sidebar_spaces.sidebar.status.failed").into(),
                        theme.danger,
                    )),
                    _ => None,
                }
            }
        } else {
            None
        };
        let needs_attention = attention_status.is_some();
        // The leading slot: the provider's brand mark rides with the title
        // (the same mark the session tab wears); Working swaps it for the
        // composer-strip pixel loader. Needs-attention rows use a status dot.
        //
        // The slot is a fixed column AND clips: a raster brand logo keeps its
        // own aspect ratio, so a wide mark centred in a 13px box would paint
        // past the row's left padding and read as a title column that shifts
        // row to row (user report). Clipping pins the column, so every title
        // starts on the same x whether the row wears a mark or not.
        let leading: AnyElement = div()
            .size(px(SIDEBAR_ACTIVE_HARNESS_ICON_SIZE))
            .flex_none()
            .overflow_hidden()
            .flex()
            .items_center()
            .justify_center()
            .when(needs_attention, |el| {
                let color = attention_status.as_ref().unwrap().1;
                el.child(div().size(px(8.0)).rounded_full().bg(color))
            })
            .when(!needs_attention && working, |el| {
                el.child(loaders::mini_glyph_spinner(
                    format!("chat-working-{id}"),
                    2.0,
                    theme.glyph,
                    cx.entity_id(),
                    cx,
                ))
            })
            .when(!needs_attention && !working, |el| {
                el.when_some(
                    provider
                        .as_ref()
                        .and_then(crate::pickers::provider_brand_icon),
                    |el, mark| {
                        el.child(
                            mark.render(px(SIDEBAR_ACTIVE_HARNESS_ICON_SIZE), theme.text_muted),
                        )
                    },
                )
            })
            .into_any_element();
        let (hover, text) = (theme.glass_hover(), theme.text);
        let selected_wash = crate::theme::glass_selected_bg();
        let subline = theme.text_muted.opacity(0.5);
        // Timestamps stay quieter than the title, but 50% muted disappeared
        // on the selected wash. 78% keeps them secondary and readable.
        let timestamp = theme.text_muted.opacity(0.78);
        let (detail_label, detail_color) = attention_status
            .as_ref()
            .map(|(label, color)| (label.clone(), *color))
            .unwrap_or_else(|| (space_name.clone(), subline));
        let select_id = id.clone();
        let menu_id = id.clone();
        let row_selector = id.clone();
        let title_selector = id.clone();
        // Hover fades over transition-colors (holt session-row.tsx) — both
        // the wash and the title brighten ride the same 150ms blend.
        let fade_key = format!("chat-row-{id}");
        // A pinned row reads like the active one (user request): same wash,
        // same steady-state brightness — placement plus emphasis only.
        let active_like = selected || pinned;
        let rest_bg = if active_like {
            selected_wash
        } else {
            crate::theme::wash(0.0)
        };
        // A selected row must NOT drift toward the hover wash: in dark the two
        // fills are identical so the blend is a no-op, but light's hover sits
        // below its near-opaque selected fill, and blending toward it visibly
        // dimmed the active row under the pointer (user report).
        let hover_bg = if active_like { selected_wash } else { hover };
        let rest_text = if active_like { text } else { text.opacity(0.8) };
        // Right cluster: routine marker, PR badge, pinned pin, and the
        // relative time — laid out in that order so the time stays the row's
        // right edge. The buttons' opacity rides the ROW's hover fade (no
        // occlude — an occluding button would un-hover the row underneath and
        // flicker; the buttons' stop-propagation clicks are separation
        // enough), and the jump chip takes the whole cluster while the hint
        // overlay is up so all nine chips read together. The chip rides in the
        // cluster's fixed-height slot so holding the modifier never reflows
        // the rows (user report: the list jittering on every modifier hold).
        // At rest the tail is the pinned pin plus the relative time; while
        // hovered the quick actions REPLACE the time in flow, so the title
        // truncates with an ellipsis right before them.
        let hovered = self.session_row_hover.chat_id.as_deref() == Some(id.as_str());
        let right: AnyElement = if let Some(label) = jump_label {
            // Cut to the sidebar PR badge's exact cloth (`pull_request_badge`,
            // Sidebar surface): pinned 16px, px 4, rounded 4, borderless
            // 0.08-fill with 0.85 text of one tone — neutral here — and the
            // label in the badge's mono at 10 MEDIUM. Any other geometry
            // reads as a second badge system on the row.
            let tone = theme.text_muted;
            div()
                .h(px(CHAT_ROW_CLUSTER_HEIGHT))
                .flex_none()
                .flex()
                .items_center()
                .child(
                    div()
                        .h(px(16.0))
                        .flex_none()
                        .flex()
                        .flex_row()
                        .items_center()
                        .px(px(4.0))
                        .rounded(px(4.0))
                        .bg(tone.opacity(0.08))
                        .text_size(crate::typography::ui_rems(10.0))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(tone.opacity(0.85))
                        .font_family(theme.font_mono.clone())
                        .child(label),
                )
                .into_any_element()
        } else {
            let hover_opacity = motion::hover_t(&fade_key);
            // Pin: pinned rows wear it permanently (glossary "Pinned (a
            // chat)"); unpinned rows reveal it on hover. Click toggles —
            // the same op the context menu's pin row drives.
            let pin_button = {
                let pin_id = id.clone();
                let pin_click = id.clone();
                div()
                    .id(SharedString::from(format!("chat-pin-{id}")))
                    .debug_selector(move || format!("chat-pin-{pin_id}"))
                    .size(px(CHAT_ROW_CLUSTER_HEIGHT))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(5.0))
                    .cursor_pointer()
                    .opacity(if pinned { 1.0 } else { hover_opacity })
                    .hover(|s| s.bg(crate::theme::wash(0.12)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.set_chat_pinned(pin_click.clone(), !pinned, cx);
                    }))
                    .tooltip({
                        let label: SharedString = if pinned {
                            t!("sidebar_spaces.chat_menu.unpin").into()
                        } else {
                            t!("sidebar_spaces.chat_menu.pin").into()
                        };
                        move |_, cx| {
                            cx.new(|_| crate::popover::TextTooltip(label.clone()))
                                .into()
                        }
                    })
                    .child(
                        icon(icons::PIN)
                            .size(px(SIDEBAR_ACTIVE_HARNESS_ICON_SIZE))
                            .flex_none()
                            .text_color(if pinned { theme.text_muted } else { subline }),
                    )
                    .into_any_element()
            };
            // Archive: hover-only quick action; it opens the same confirm
            // dialog as the context menu's Archive row.
            let archive_button = {
                let archive_id = id.clone();
                let archive_click = id.clone();
                div()
                    .id(SharedString::from(format!("chat-archive-{id}")))
                    .debug_selector(move || format!("chat-archive-{archive_id}"))
                    .size(px(CHAT_ROW_CLUSTER_HEIGHT))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(5.0))
                    .cursor_pointer()
                    .opacity(hover_opacity)
                    .hover(|s| s.bg(crate::theme::wash(0.12)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.request_archive_chat(archive_click.clone(), cx);
                    }))
                    .tooltip({
                        let label: SharedString = t!("sidebar_spaces.chat_menu.archive").into();
                        move |_, cx| {
                            cx.new(|_| crate::popover::TextTooltip(label.clone()))
                                .into()
                        }
                    })
                    .child(
                        icon(icons::ARCHIVE_MINIMALISTIC)
                            .size(px(SIDEBAR_ACTIVE_HARNESS_ICON_SIZE))
                            .flex_none()
                            .text_color(subline),
                    )
                    .into_any_element()
            };
            let menu_button = hovered.then(|| {
                let menu_open_id = id.clone();
                let menu_selector = id.clone();
                div()
                    .id(SharedString::from(format!("chat-menu-{id}")))
                    .debug_selector(move || format!("chat-menu-{menu_selector}"))
                    .size(px(CHAT_ROW_CLUSTER_HEIGHT))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(5.0))
                    .cursor_pointer()
                    .opacity(if detailed { hover_opacity } else { 1.0 })
                    .hover(|s| s.bg(crate::theme::wash(0.12)))
                    .on_click(
                        cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                            cx.stop_propagation();
                            let gpui::ClickEvent::Mouse(click) = event else {
                                return;
                            };
                            this.open_chat_menu(
                                menu_open_id.clone(),
                                click.up.position,
                                window,
                                cx,
                            );
                        }),
                    )
                    .child(
                        icon(icons::MENU_DOTS)
                            .size(px(14.0))
                            .flex_none()
                            .text_color(theme.text_muted),
                    )
                    .into_any_element()
            });
            let mut right_row = div()
                .h(px(CHAT_ROW_CLUSTER_HEIGHT))
                .flex_none()
                .flex()
                .items_center()
                .gap(px(CHAT_ROW_ACTION_GAP))
                // A Routine's folded run row: the clock marks it, the count
                // shows past the first run.
                .when_some(routine_runs, |el, runs| {
                    el.child(
                        icon(icons::CLOCK_CIRCLE)
                            .size(px(SIDEBAR_ACTIVE_HARNESS_ICON_SIZE))
                            .flex_none()
                            .text_color(subline),
                    )
                    .when(runs > 1, |el| {
                        let count_id = id.clone();
                        el.child(
                            div()
                                .id(SharedString::from(format!("chat-runs-{id}")))
                                .debug_selector(move || format!("chat-runs-{count_id}"))
                                .text_size(crate::typography::ui_rems(11.0))
                                .text_color(subline)
                                .child(SharedString::from(format!("\u{d7}{runs}"))),
                        )
                    })
                })
                .when_some(change_request, |el, summary| {
                    el.child(crate::change_requests::pull_request_badge(
                        format!("chat-pr-{id}").into(),
                        summary,
                        crate::change_requests::ChangeRequestBadgeSurface::Sidebar,
                        theme,
                    ))
                });
            if detailed {
                // At rest the tail is only the pinned pin (if any) and the
                // timestamp; hovered, the quick actions take the time's
                // place so the title ellipsizes right before them.
                if hovered {
                    right_row = right_row
                        .child(pin_button)
                        .child(archive_button)
                        .when_some(menu_button, |el, button| el.child(button));
                } else {
                    right_row = right_row.when(pinned, |el| el.child(pin_button)).child(
                        div()
                            .text_size(crate::typography::ui_rems(11.0))
                            .text_color(timestamp)
                            .whitespace_nowrap()
                            .child(time_ago),
                    );
                }
                right_row.into_any_element()
            } else {
                // Project rows follow the same rule: the relative time at
                // rest, the quick actions on hover.
                if hovered {
                    right_row = right_row
                        .child(pin_button)
                        .child(archive_button)
                        .when_some(menu_button, |el, button| el.child(button));
                } else {
                    right_row = right_row.when(pinned, |el| el.child(pin_button)).child(
                        div()
                            .text_size(crate::typography::ui_rems(11.0))
                            .text_color(timestamp)
                            .whitespace_nowrap()
                            .child(time_ago),
                    );
                }
                right_row.into_any_element()
            }
        };
        let hover_fade = motion::hover_listener(fade_key.clone());
        let hover_id = id.clone();
        let show_card = self.session_row_hover.is_visible(&id);
        let card = SessionRowCard {
            title: title.clone(),
            space_name: space_name.clone(),
            space_icon,
            path: space_path,
            branch,
        };
        let wash = motion::hover_blend(&fade_key, rest_bg, hover_bg);
        let wash_selector = id.clone();
        div()
            .id(SharedString::from(format!("chat-{id}")))
            .debug_selector(move || format!("chat-{row_selector}"))
            .relative()
            .flex()
            .flex_row()
            .items_center()
            .h(px(self.sidebar_row_height()))
            .when(!nested, |row| row.rounded(px(8.0)).bg(wash))
            .when(nested, |row| {
                row.child(
                    div()
                        .debug_selector(move || format!("chat-wash-{wash_selector}"))
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .right_0()
                        .left(px(SIDEBAR_NESTED_ROW_WASH_INSET))
                        .rounded(px(8.0))
                        .bg(wash),
                )
            })
            // Project rows indent past their group header's folder glyph;
            // detailed rows align directly with their group heading.
            .pl(px(if detailed {
                Theme::SPACE_SM
            } else {
                Theme::SPACE_SM + SIDEBAR_ROW_GROUP_INDENT
            }))
            .pr(px(Theme::SPACE_SM))
            .text_color(motion::hover_blend(&fade_key, rest_text, text))
            // No selection ring (user request) — the wash alone marks the
            // active row. One hover listener drives both the wash/quick-action
            // fade and the delayed identity card.
            .on_hover(cx.listener(move |this, hovered, window, cx| {
                hover_fade(hovered, window, cx);
                this.on_session_row_hover(hover_id.clone(), *hovered, cx);
            }))
            .when(show_card, |row| {
                row.child(session_row_card_layer(card, theme))
            })
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.open_chat(select_id.clone(), cx);
            }))
            .on_drag(
                ChatRowDrag {
                    chat_id: id.clone(),
                    title: title.clone(),
                },
                move |payload, _point, _, cx| {
                    let title = payload.title.clone();
                    cx.stop_propagation();
                    cx.new(|_| ChatRowGhost {
                        title,
                        width: ghost_width,
                        height: ghost_height,
                    })
                },
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    this.open_chat_menu(menu_id.clone(), event.position, window, cx);
                }),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(SIDEBAR_ACTIVE_HARNESS_TITLE_GAP))
                    .when(
                        !detailed || (timeline && working) || needs_attention,
                        |el| el.child(leading),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .justify_center()
                            .when(detailed, |el| {
                                el.child(
                                    div()
                                        .debug_selector({
                                            let selector = title_selector.clone();
                                            move || {
                                                if needs_attention {
                                                    format!("chat-status-{selector}")
                                                } else {
                                                    format!("chat-space-{selector}")
                                                }
                                            }
                                        })
                                        .w_full()
                                        .truncate()
                                        .text_size(crate::typography::ui_rems(11.0))
                                        .line_height(px(14.0))
                                        .text_color(detail_color)
                                        .child(detail_label),
                                )
                            })
                            .child(
                                div()
                                    .debug_selector(move || format!("chat-title-{title_selector}"))
                                    .w_full()
                                    .truncate()
                                    .text_size(crate::typography::ui_rems(13.0))
                                    .line_height(px(17.0))
                                    .child(title),
                            ),
                    )
                    .child(right),
            )
            .into_any_element()
    }

    /// Chat-mode sidebar (spaces overhaul): window-control strip, the Spaces
    /// section (folder rows, add-space), the global Active sessions
    /// list, the notice strip, and the UserMenu.
    /// The global connection line. `None` while healthy (`Connected`) or on
    /// local profiles (`Disabled`) — and the engine's degrade grace means it
    /// only exists during REAL outages, never join/wake blips. No surface,
    /// no border (v0.2.12 feedback): a bare spinner + faint caption while
    /// reconnecting; an amber dot only when the OS says offline. The
    /// transport error belongs in logs, not the sidebar.
    pub(super) fn render_connection_pill(
        &self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        use holt_proto::ConnectivityState as S;
        let conn = self.state.read(cx).connectivity.clone();
        let (label, glyph): (SharedString, AnyElement) = match conn.state {
            S::Disabled | S::Connected => return None,
            S::Offline => (
                t!("sidebar_spaces.sidebar.offline").into(),
                div()
                    .size(px(5.0))
                    .rounded_full()
                    .bg(theme.warning)
                    .into_any_element(),
            ),
            S::Reconnecting => (
                t!("sidebar_spaces.sidebar.reconnecting").into(),
                loaders::mini_mono_spinner(
                    "connection-spinner",
                    2.0,
                    theme.text_muted,
                    cx.entity_id(),
                    cx,
                )
                .into_any_element(),
            ),
        };
        Some(
            crate::motion::fade_quick(
                "connection-pill",
                div()
                    .id("connection-pill")
                    .mx(px(Theme::SPACE_SM + 4.0))
                    .mb(px(Theme::SPACE_SM))
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(glyph)
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(crate::typography::ui_rems(11.0))
                            .text_color(theme.text_faint)
                            .child(label),
                    ),
            )
            .into_any_element(),
        )
    }

    pub(super) fn render_chat_sidebar(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // Keyed rows: (stable key, estimated height, element) — the key + height
        // list drives the resort FLIP diff below (attention-bucket
        // promotions glide; cleared rows just go).
        let keyed: Vec<(String, f32, AnyElement)> = self.render_active_rows(theme, cx);

        // A drag released off the list never reaches `on_drop`.
        if self.sidebar_drag.is_some() && !cx.has_active_drag() {
            self.sidebar_drag = None;
        }
        // Drag geometry from the last render, top to bottom: each row's place
        // and the visible span of the group it belongs to. The drop math is
        // group-local — a session reorders only within its own space group,
        // and a pointer over another project is outside the span.
        let geometry = self.sidebar_drag_geometry.clone().unwrap_or_default();
        let dragging = self
            .sidebar_drag
            .as_ref()
            .map(|d| format!("c:{}", d.chat_id));
        // The insertion line's y — inside the dragged row's own group, and
        // hidden on slots that would leave the row where it is.
        let row_height = self.sidebar_row_height();
        let drop_line_y = self
            .sidebar_drag
            .as_ref()
            .and_then(|drag| sidebar_drop_line_y(&geometry, &drag.chat_id, drag.slot?, row_height));

        // Resort glide: when the ORDER of a live
        // list changes (new activity resort, grouping flip), surviving rows
        // glide from their old y to the new one — layout is already at the new
        // position; the offset is a paint-only relative inset animated to 0
        // over 260ms cubic-bezier(0.22,1,0.36,1). New rows fade in; removals
        // just go (matching the original). First fill and chat switches (which
        // don't reorder) never animate.
        let order: Vec<(String, f32)> = keyed.iter().map(|(k, h, _)| (k.clone(), *h)).collect();
        if self.sidebar_prev_order != order {
            let key_order_changed = sidebar_key_order_changed(&self.sidebar_prev_order, &order);
            if !self.sidebar_prev_order.is_empty() {
                // A disclosure already animates its own body height. Applying
                // FLIP offsets when only keyed heights change double-counts
                // that movement, leaving gaps and momentary overlaps between
                // the first group, following groups, and Archived.
                let offsets = if key_order_changed {
                    resort_offsets(&self.sidebar_prev_order, &order, SIDEBAR_LIST_GAP)
                } else {
                    std::collections::HashMap::new()
                };
                let prev_keys: std::collections::HashSet<&str> = self
                    .sidebar_prev_order
                    .iter()
                    .map(|(k, _)| k.as_str())
                    .collect();
                let new_keys: std::collections::HashSet<String> = order
                    .iter()
                    .filter(|(k, _)| !prev_keys.contains(k.as_str()))
                    .map(|(k, _)| k.clone())
                    .collect();
                if key_order_changed && (!offsets.is_empty() || !new_keys.is_empty()) {
                    self.resort_epoch += 1;
                    self.sidebar_resort = offsets;
                    self.sidebar_new_keys = new_keys;
                }
            }
            self.sidebar_prev_order = order;
        }
        let epoch = self.resort_epoch;
        let order_keys: Vec<String> = keyed.iter().map(|(key, _, _)| key.clone()).collect();
        let list_items: Vec<AnyElement> = keyed
            .into_iter()
            .map(|(key, _, element)| {
                if let Some(dy) = self.sidebar_resort.get(&key).copied() {
                    let id = SharedString::from(format!("resort-{epoch}-{key}"));
                    div()
                        .child(element)
                        .with_animation(id, RESORT.animation(), move |el, t| {
                            el.relative().top(px(dy * (1.0 - t)))
                        })
                        .into_any_element()
                } else if self.sidebar_new_keys.contains(&key) {
                    let id = SharedString::from(format!("row-in-{epoch}-{key}"));
                    motion::fade_quick(id, div().child(element)).into_any_element()
                } else {
                    element
                }
            })
            .zip(order_keys)
            .map(|(element, key)| {
                if dragging.as_deref() == Some(key.as_str()) {
                    div().opacity(0.4).child(element).into_any_element()
                } else {
                    element
                }
            })
            .collect();

        // The space filter lives ABOVE the scroll region (fixed) so its
        // dropdown can float without being clipped by the list's overflow.
        let filter_row = self.render_spaces_filter(theme, cx);

        div()
            .w(px(self.settings.sidebar_width))
            .h_full()
            .flex()
            .flex_col()
            // (No titlebar strip: the unified window titlebar spans the whole
            // window above this column.)
            .child(filter_row)
            .child(
                div().relative().flex_1().min_h_0().child(
                    div()
                        .id("sidebar-lists")
                        .size_full()
                        .overflow_y_scroll()
                        .track_scroll(&self.sidebar_scroll)
                        .px(px(Theme::SPACE_SM))
                        .flex()
                        .flex_col()
                        // No "Sessions" header (user request) — the list
                        // is the whole column; a little air stands in.
                        .pt(px(SIDEBAR_LIST_TOP_INSET))
                        // The scroller (not the row column) is the drop
                        // target so the empty space under the last row
                        // still takes a drop; y reads in content
                        // coordinates (offset.y is negative when scrolled).
                        .on_drag_move::<ChatRowDrag>(cx.listener(
                            move |this, event: &gpui::DragMoveEvent<ChatRowDrag>, _, cx| {
                                let chat_id = &event.drag(cx).chat_id;
                                let pointer = event.event.position;
                                match &mut this.sidebar_drag {
                                    Some(drag) if drag.chat_id == *chat_id => {
                                        drag.pointer = pointer;
                                    }
                                    _ => {
                                        this.sidebar_drag = Some(SidebarRowDragState {
                                            chat_id: chat_id.clone(),
                                            slot: None,
                                            pointer,
                                            scroll_task: None,
                                        })
                                    }
                                }
                                this.refresh_sidebar_drag_slot(cx);
                                this.schedule_sidebar_drag_scroll(cx);
                            },
                        ))
                        .on_drop(cx.listener(|this, payload: &ChatRowDrag, _, cx| {
                            let pointer = this.sidebar_drag.take().map(|drag| drag.pointer);
                            if let Some(pointer) = pointer {
                                this.drop_sidebar_row(&payload.chat_id, pointer, cx);
                            }
                            cx.notify();
                        }))
                        .child(if !list_items.is_empty() {
                            div()
                                .relative()
                                .flex()
                                .flex_col()
                                .gap(px(SIDEBAR_LIST_GAP))
                                .children(list_items)
                                .when_some(drop_line_y, |el, y| {
                                    el.child(
                                        div()
                                            .absolute()
                                            .left(px(4.0))
                                            .right(px(4.0))
                                            .top(px(y - 1.0))
                                            .h(px(2.0))
                                            .rounded(px(1.0))
                                            .bg(theme.accent),
                                    )
                                })
                                .into_any_element()
                        } else {
                            div()
                                .px(px(Theme::SPACE_SM))
                                .pb(px(Theme::SPACE_SM))
                                .text_size(crate::typography::ui_rems(12.0))
                                .text_color(theme.text_faint)
                                .child(t!("sidebar_spaces.sidebar.no_sessions"))
                                .into_any_element()
                        }),
                ),
            )
            // Global connection pill (durable-by-design UI truth): appears
            // whenever the edge posture is degraded; hidden while healthy —
            // appearing IS the signal.
            .when_some(self.render_connection_pill(theme, cx), |el, pill| {
                el.child(pill)
            })
            // Settings, an available update, and the "..." nav menu share
            // the pinned bottom row. The row stretches its children
            // vertically so the icon buttons are exactly as tall as the
            // Settings row above/beside them.
            .child(
                div()
                    .mt(px(Theme::SPACE_SM))
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_stretch()
                    .child(
                        sidebar_bottom_row(
                            "sidebar-settings",
                            icons::SETTINGS_MINIMALISTIC,
                            t!("sidebar_spaces.sidebar.settings").into(),
                            theme,
                        )
                        .flex_1()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.open_settings(SettingsSection::General, cx)
                        })),
                    )
                    .when_some(self.render_update_button(theme, cx), |el, button| {
                        el.child(
                            div()
                                .mr(px(Theme::SPACE_SM))
                                .mb(px(Theme::SPACE_MD))
                                .flex_none()
                                // The row stretches its children to the
                                // Settings row's height; centre the disc in
                                // that box so its middle matches the row's.
                                .flex()
                                .items_center()
                                .child(button),
                        )
                    })
                    .child(
                        div()
                            .mr(px(Theme::SPACE_SM))
                            .mb(px(12.0))
                            .flex_none()
                            .flex()
                            .items_center()
                            .child(self.render_nav_menu_trigger(theme, cx)),
                    ),
            )
            .into_any_element()
    }

    /// Re-derive the drop slot from the pointer and the scroller's live
    /// bounds/offset — after a pointer move or an autoscroll step. Content
    /// y: offset.y is negative when scrolled.
    fn refresh_sidebar_drag_slot(&mut self, cx: &mut Context<Self>) {
        let bounds = self.sidebar_scroll.bounds();
        let offset_y = f32::from(self.sidebar_scroll.offset().y);
        let row_height = self.sidebar_row_height();
        let geometry = self.sidebar_drag_geometry.clone();
        let Some(drag) = self.sidebar_drag.as_mut() else {
            return;
        };
        let slot = bounds
            .contains(&drag.pointer)
            .then(|| {
                let geometry = geometry.as_ref()?;
                let y = f32::from(drag.pointer.y)
                    - f32::from(bounds.top())
                    - offset_y
                    - SIDEBAR_LIST_TOP_INSET;
                sidebar_drop_slot(geometry, &drag.chat_id, y, row_height)
            })
            .flatten();
        if drag.slot != slot {
            drag.slot = slot;
            cx.notify();
        }
    }

    /// Edge autoscroll while a row drags: the transcript's selection ramp
    /// (`selection_scroll_step`), ticking until the pointer leaves the edge
    /// band, the list hits its end, or the drag ends.
    fn schedule_sidebar_drag_scroll(&mut self, cx: &mut Context<Self>) {
        let bounds = self.sidebar_scroll.bounds();
        let Some(drag) = self.sidebar_drag.as_mut() else {
            return;
        };
        let pointer = drag.pointer;
        let over_column = pointer.x >= bounds.left() && pointer.x <= bounds.right();
        if drag.scroll_task.is_some()
            || !over_column
            || crate::transcript::selection_scroll_step(bounds, pointer) == 0.0
        {
            return;
        }
        drag.scroll_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(
                    crate::transcript::SELECTION_SCROLL_TICK_MS,
                ))
                .await;
            let _ = this.update(cx, |this, cx| this.step_sidebar_drag_scroll(cx));
        }));
    }

    fn step_sidebar_drag_scroll(&mut self, cx: &mut Context<Self>) {
        if !cx.has_active_drag() {
            self.sidebar_drag = None;
            cx.notify();
            return;
        }
        let Some(drag) = self.sidebar_drag.as_mut() else {
            return;
        };
        drag.scroll_task = None;
        let step =
            crate::transcript::selection_scroll_step(self.sidebar_scroll.bounds(), drag.pointer);
        let mut offset = self.sidebar_scroll.offset();
        let max = f32::from(self.sidebar_scroll.max_offset().y);
        let next = (f32::from(offset.y) - step).clamp(-max, 0.0);
        if next == f32::from(offset.y) {
            return;
        }
        offset.y = px(next);
        self.sidebar_scroll.set_offset(offset);
        self.refresh_sidebar_drag_slot(cx);
        cx.notify();
        self.schedule_sidebar_drag_scroll(cx);
    }

    /// Commit a session-row drop within the dragged row's own group. Both the
    /// full group and the every-space baseline use the sort on screen at the
    /// release, so switching to Manual cannot resurrect an older order or
    /// promote disclosure-hidden rows ahead of the drop target.
    fn drop_sidebar_row(&mut self, chat_id: &str, pointer: Point<Pixels>, cx: &mut Context<Self>) {
        let bounds = self.sidebar_scroll.bounds();
        if !bounds.contains(&pointer) {
            return;
        }
        let Some(geometry) = self.sidebar_drag_geometry.clone() else {
            return;
        };
        // The release position decides the drop, and it reads the same
        // geometry the line just did: a slot measured when the pointer
        // entered the row cannot outlive a render that moved it.
        let y = f32::from(pointer.y)
            - f32::from(bounds.top())
            - f32::from(self.sidebar_scroll.offset().y)
            - SIDEBAR_LIST_TOP_INSET;
        let Some(slot) = sidebar_drop_slot(&geometry, chat_id, y, self.sidebar_row_height()) else {
            return;
        };
        let Some(group_ids) = self.sidebar_group_order(chat_id, cx) else {
            return;
        };
        let order = self.sidebar_order_for(None, cx);
        let Some(order) = reorder_sidebar_group(order, &group_ids, chat_id, slot) else {
            return;
        };
        self.settings.sidebar_order = order;
        self.settings.sidebar_sort = SidebarSort::Manual;
        self.schedule_save(cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- sidebar resort FLIP diff (§1.6) ----

    fn keys(list: &[(&str, f32)]) -> Vec<(String, f32)> {
        list.iter().map(|(k, h)| (k.to_string(), *h)).collect()
    }

    #[test]
    fn sidebar_row_height_matches_the_single_line_row() {
        // One centered identity/action line — the same geometry the FLIP
        // resort and drop math use.
        assert_eq!(CHAT_ROW_HEIGHT, 34.0);
    }

    struct GroupedSidebarHarness {
        shell: Entity<Shell>,
        _observe: Subscription,
    }

    impl Render for GroupedSidebarHarness {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let theme = Theme::of(cx).clone();
            self.shell
                .update(cx, |shell, cx| shell.render_chat_sidebar(&theme, cx))
        }
    }

    /// One project whose rows are `a0` through `aN` in recency order.
    fn recency_drop_shell(cx: &mut gpui::TestAppContext, row_count: usize) -> Entity<Shell> {
        use holt_proto::Space;

        cx.update(|cx| cx.set_global(Theme::default()));
        let state = cx.new(|_| {
            let mut state = AppState::new();
            state.spaces = vec![Space {
                id: "space-a".into(),
                device_id: "d".into(),
                path: "/tmp/alpha".into(),
                name: Some("Alpha".into()),
                git_detected: false,
                git_checked_at: None,
                checkout_id: None,
                created_at: Utc::now(),
            }];
            state.chats = (0..row_count)
                .map(|ix| {
                    let mut chat = chat_list_test_chat(&format!("a{ix}"));
                    let at = Utc::now() + chrono::Duration::seconds(100 - ix as i64);
                    chat.created_at = at;
                    chat.last_message_at = Some(at);
                    chat.space_id = Some("space-a".into());
                    chat
                })
                .collect();
            state
        });
        cx.new(|cx| {
            Shell::new(
                state.clone(),
                EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            )
        })
    }

    /// Sessions file under their space's collapsible header: one group per
    /// space, rows between their group's header and the next one's.
    #[gpui::test]
    fn sessions_group_under_their_space_headers(cx: &mut gpui::TestAppContext) {
        use holt_proto::Space;

        cx.update(|cx| cx.set_global(Theme::default()));
        let state = cx.new(|_| {
            let mut state = AppState::new();
            state.spaces = vec![
                Space {
                    id: "space-a".into(),
                    device_id: "d".into(),
                    path: "/tmp/alpha".into(),
                    name: Some("Alpha".into()),
                    git_detected: false,
                    git_checked_at: None,
                    checkout_id: None,
                    created_at: Utc::now(),
                },
                Space {
                    id: "space-b".into(),
                    device_id: "d".into(),
                    path: "/tmp/beta".into(),
                    name: Some("Beta".into()),
                    git_detected: false,
                    git_checked_at: None,
                    checkout_id: None,
                    created_at: Utc::now(),
                },
            ];
            let mut one = chat_list_test_chat("c-1");
            one.space_id = Some("space-a".into());
            one.title = Some("Alpha session".into());
            // One row wears a provider mark, the other does not — their title
            // columns must still land on the same x.
            one.config = Some(holt_proto::ChatConfig {
                provider: holt_proto::ProviderId("anthropic".into()),
                model: "claude".into(),
                reasoning: None,
                model_options: Default::default(),
                permission_mode: Default::default(),
                scope: Default::default(),
            });
            let mut two = chat_list_test_chat("c-2");
            two.space_id = Some("space-b".into());
            two.title = Some("Beta session".into());
            state.chats = vec![one, two];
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
        let (_, cx) = cx.add_window_view(|_, cx| {
            let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
            shell.update(cx, |_, cx| cx.notify());
            GroupedSidebarHarness {
                shell: shell.clone(),
                _observe,
            }
        });
        // The disclosure body animates its height open — a parked test clock
        // never finishes it; reduce motion completes on the first layout.
        cx.update(|_, cx| cx.set_reduce_motion(true));
        cx.run_until_parked();

        let alpha = cx
            .debug_bounds("sidebar-group-list:space-a")
            .expect("alpha group header");
        let beta = cx
            .debug_bounds("sidebar-group-list:space-b")
            .expect("beta group header");
        let row_a = cx.debug_bounds("chat-c-1").expect("alpha row");
        let row_b = cx.debug_bounds("chat-c-2").expect("beta row");
        // The leading provider mark is a fixed, clipped column: a row with a
        // mark and a row without one start their titles on the same x.
        let title_a = cx
            .debug_bounds("chat-title-c-1")
            .expect("alpha title column");
        let title_b = cx
            .debug_bounds("chat-title-c-2")
            .expect("beta title column");
        assert_eq!(
            title_a.left(),
            title_b.left(),
            "provider marks must not shift the title column"
        );
        // The two chats share one `created_at` instant in the test, so the
        // groups' relative order is not fixed — assert the pairing, not
        // which space sorts first.
        let (top_group, bottom_group, top_row, bottom_row) = if alpha.top() < beta.top() {
            (alpha, beta, row_a, row_b)
        } else {
            (beta, alpha, row_b, row_a)
        };
        assert!(top_group.bottom() <= top_row.top(), "row under its group");
        assert!(
            top_row.bottom() <= bottom_group.top(),
            "groups do not interleave"
        );
        assert!(
            bottom_group.bottom() <= bottom_row.top(),
            "row under its group"
        );

        // The header carries no count: its chevron owns the right-edge slot
        // the hover plus swaps into, so the two share a centre.
        let chevron = cx
            .debug_bounds("sidebar-chevron-group:list:space-a")
            .expect("alpha chevron");
        let plus = cx
            .debug_bounds("group-new-session-space-a")
            .expect("alpha plus");
        assert!(
            (chevron.center().x - plus.center().x).abs() < px(0.5),
            "the chevron sits where the plus swaps in"
        );
        assert!(
            ((alpha.right() - chevron.right()) - px(8.0)).abs() < px(0.5),
            "the chevron sits at the header's right edge, inside its padding"
        );

        // The header's hover plus starts a session in that space: the
        // new-session canvas targets it (no chat selected), without moving
        // the sidebar's filter.
        cx.simulate_click(plus.center(), Default::default());
        cx.run_until_parked();
        state.update(&mut *cx, |state, _| {
            assert_eq!(state.selected_space.as_deref(), Some("space-a"));
            assert!(state.selected_chat.is_none(), "the canvas is a new session");
        });
    }

    /// A release over another project is no drop: the dragged row stays in
    /// its own group, and only a release inside that group moves it.
    #[gpui::test]
    fn dragging_a_session_over_another_project_moves_nothing(cx: &mut gpui::TestAppContext) {
        use holt_proto::Space;

        cx.update(|cx| cx.set_global(Theme::default()));
        let state = cx.new(|_| {
            let mut state = AppState::new();
            state.spaces = vec![
                Space {
                    id: "space-a".into(),
                    device_id: "d".into(),
                    path: "/tmp/alpha".into(),
                    name: Some("Alpha".into()),
                    git_detected: false,
                    git_checked_at: None,
                    checkout_id: None,
                    created_at: Utc::now(),
                },
                Space {
                    id: "space-b".into(),
                    device_id: "d".into(),
                    path: "/tmp/beta".into(),
                    name: Some("Beta".into()),
                    git_detected: false,
                    git_checked_at: None,
                    checkout_id: None,
                    created_at: Utc::now(),
                },
            ];
            let row = |id: &str, space: &str| {
                let mut chat = chat_list_test_chat(id);
                chat.space_id = Some(space.into());
                chat.title = Some(id.into());
                chat
            };
            state.chats = vec![
                row("a1", "space-a"),
                row("a2", "space-a"),
                row("b1", "space-b"),
                row("b2", "space-b"),
            ];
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
        shell.update(cx, |shell, cx| {
            shell.settings.sidebar_order = ids(&["a1", "a2", "b1", "b2"]);
            shell.settings.sidebar_sort = SidebarSort::Manual;
            cx.notify();
        });
        let (_, cx) = cx.add_window_view(|_, cx| {
            let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
            GroupedSidebarHarness {
                shell: shell.clone(),
                _observe,
            }
        });
        cx.update(|_, cx| cx.set_reduce_motion(true));
        cx.run_until_parked();

        let before = ids(&["a1", "a2", "b1", "b2"]);

        // Over Beta's row: nothing happens.
        let beta_row = cx.debug_bounds("chat-b1").expect("beta row");
        shell.update(cx, |shell, cx| {
            shell.drop_sidebar_row("a1", beta_row.center(), cx);
            assert_eq!(shell.settings.sidebar_order, before);
        });

        // Under Alpha's last row: the row moves within Alpha only.
        let alpha_row = cx.debug_bounds("chat-a2").expect("alpha row");
        let inside = Point::new(alpha_row.center().x, alpha_row.bottom() - px(2.0));
        shell.update(cx, |shell, cx| {
            shell.drop_sidebar_row("a1", inside, cx);
            assert_eq!(shell.settings.sidebar_order, ids(&["a2", "a1", "b1", "b2"]));
        });
    }

    /// A first drop in a folded project ranks the whole group, not just the
    /// five rendered preview rows; otherwise Manual promotes the unranked tail.
    #[gpui::test]
    fn first_drop_in_a_folded_project_keeps_the_target_second(cx: &mut gpui::TestAppContext) {
        let shell = recency_drop_shell(cx, 11);
        shell.update(cx, |shell, cx| {
            shell.settings.sidebar_order = ids(&["a0"]);
            shell.settings.sidebar_sort = SidebarSort::LastUpdated;
            cx.notify();
        });
        let (_, cx) = cx.add_window_view(|_, cx| {
            let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
            GroupedSidebarHarness {
                shell: shell.clone(),
                _observe,
            }
        });
        cx.update(|_, cx| cx.set_reduce_motion(true));
        cx.run_until_parked();

        shell.read_with(cx, |shell, _| {
            assert_eq!(
                shell
                    .sidebar_drag_geometry
                    .as_ref()
                    .map(|geometry| geometry.len()),
                Some(5),
                "the project starts folded to its five-row preview"
            );
        });
        let second = cx.debug_bounds("chat-a1").expect("second row");
        let inside = Point::new(second.center().x, second.bottom() - px(2.0));
        shell.update(cx, |shell, cx| {
            shell.drop_sidebar_row("a0", inside, cx);
            assert_eq!(
                shell.sidebar_order_for(None, cx),
                ids(&[
                    "a1", "a0", "a2", "a3", "a4", "a5", "a6", "a7", "a8", "a9", "a10",
                ])
            );
            assert_eq!(shell.settings.sidebar_order.len(), 11);
        });
    }

    /// A drop from a non-Manual view starts from that view's order, rather
    /// than restoring a stale Manual sequence around the new neighbour.
    #[gpui::test]
    fn first_drop_from_recency_ignores_stale_manual_order(cx: &mut gpui::TestAppContext) {
        let shell = recency_drop_shell(cx, 4);
        shell.update(cx, |shell, cx| {
            shell.settings.sidebar_order = ids(&["a3", "a2", "a1", "a0"]);
            shell.settings.sidebar_sort = SidebarSort::LastUpdated;
            cx.notify();
        });
        let (_, cx) = cx.add_window_view(|_, cx| {
            let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
            GroupedSidebarHarness {
                shell: shell.clone(),
                _observe,
            }
        });
        cx.update(|_, cx| cx.set_reduce_motion(true));
        cx.run_until_parked();

        shell.update(cx, |shell, cx| {
            assert_eq!(
                shell.sidebar_order_for(None, cx),
                ids(&["a0", "a1", "a2", "a3"])
            );
        });
        let second = cx.debug_bounds("chat-a1").expect("second row");
        let inside = Point::new(second.center().x, second.bottom() - px(2.0));
        shell.update(cx, |shell, cx| {
            shell.drop_sidebar_row("a0", inside, cx);
            assert_eq!(
                shell.sidebar_order_for(None, cx),
                ids(&["a1", "a0", "a2", "a3"])
            );
        });
    }

    #[gpui::test]
    fn timeline_groups_render_project_lines_and_taller_rows(cx: &mut gpui::TestAppContext) {
        use holt_proto::Space;

        cx.update(|cx| cx.set_global(Theme::default()));
        let now = Utc::now();
        let state = cx.new(|_| {
            let mut state = AppState::new();
            state.spaces = vec![
                Space {
                    id: "space-a".into(),
                    device_id: "d".into(),
                    path: "/tmp/alpha".into(),
                    name: Some("Alpha".into()),
                    git_detected: false,
                    git_checked_at: None,
                    checkout_id: None,
                    created_at: now,
                },
                Space {
                    id: "space-b".into(),
                    device_id: "d".into(),
                    path: "/tmp/beta".into(),
                    name: Some("Beta".into()),
                    git_detected: false,
                    git_checked_at: None,
                    checkout_id: None,
                    created_at: now,
                },
            ];
            let mut today = chat_list_test_chat("c-today");
            today.space_id = Some("space-a".into());
            today.title = Some("Today's session".into());
            today.created_at = now;
            today.last_message_at = Some(now);
            let mut yesterday = chat_list_test_chat("c-yesterday");
            yesterday.space_id = Some("space-b".into());
            yesterday.title = Some("Yesterday's session".into());
            yesterday.created_at = now - chrono::Duration::days(1);
            yesterday.last_message_at = Some(now - chrono::Duration::days(1));
            state.chats = vec![yesterday, today];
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
        shell.update(cx, |shell, cx| {
            shell.settings.sidebar_organization = SidebarOrganization::ByTimeline;
            cx.notify();
        });
        let (_, cx) = cx.add_window_view(|_, cx| {
            let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
            GroupedSidebarHarness {
                shell: shell.clone(),
                _observe,
            }
        });
        cx.update(|_, cx| cx.set_reduce_motion(true));
        cx.run_until_parked();

        let today = cx
            .debug_bounds("sidebar-group-list:timeline:today")
            .expect("today group header");
        let yesterday = cx
            .debug_bounds("sidebar-group-list:timeline:yesterday")
            .expect("yesterday group header");
        assert!(today.top() < yesterday.top());
        assert!(cx.debug_bounds("chat-space-c-today").is_some());
        assert!(cx.debug_bounds("chat-space-c-yesterday").is_some());
        let row = cx.debug_bounds("chat-c-today").expect("timeline row");
        let project = cx.debug_bounds("chat-space-c-today").expect("project line");
        let title = cx.debug_bounds("chat-title-c-today").expect("title line");
        assert!(project.bottom() <= title.top());
        assert!(title.bottom() <= row.bottom());
        assert_eq!(f32::from(row.size.height), DETAILED_CHAT_ROW_HEIGHT);
        assert!(cx.debug_bounds("sidebar-group-list:space-a").is_none());
    }

    #[gpui::test]
    fn attention_groups_render_status_lines_and_idle(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| cx.set_global(Theme::default()));
        let now = Utc::now();
        let state = cx.new(|_| {
            let mut state = AppState::new();
            state.spaces = vec![holt_proto::Space {
                id: "space-a".into(),
                device_id: "d".into(),
                path: "/tmp/alpha".into(),
                name: Some("Alpha".into()),
                git_detected: false,
                git_checked_at: None,
                checkout_id: None,
                created_at: now,
            }];
            state.chats = [
                ("c-working", 2),
                ("c-awaiting", 5),
                ("c-errored", 18),
                ("c-completed", 12),
                ("c-idle", 60),
            ]
            .into_iter()
            .map(|(id, minutes)| {
                let mut chat = chat_list_test_chat(id);
                chat.space_id = Some("space-a".into());
                chat.title = Some(id.into());
                chat.created_at = now - chrono::Duration::days(1);
                chat.last_message_at = Some(now - chrono::Duration::minutes(minutes));
                if id == "c-idle" {
                    chat.last_seen_at = Some(now);
                }
                chat
            })
            .collect();
            state.sessions = [
                ("c-working", holt_proto::SessionStatus::Working),
                ("c-awaiting", holt_proto::SessionStatus::AwaitingInput),
                ("c-errored", holt_proto::SessionStatus::Errored),
            ]
            .into_iter()
            .map(|(chat_id, status)| holt_proto::Session {
                chat_id: chat_id.into(),
                device_id: "d".into(),
                status,
                started_at: Some(now),
                updated_at: now,
            })
            .collect();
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
        shell.update(cx, |shell, cx| {
            shell.settings.sidebar_organization = SidebarOrganization::ByAttention;
            cx.notify();
        });
        let (_, cx) = cx.add_window_view(|_, cx| {
            let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
            GroupedSidebarHarness {
                shell: shell.clone(),
                _observe,
            }
        });
        cx.update(|_, cx| cx.set_reduce_motion(true));
        cx.run_until_parked();

        let needs = cx
            .debug_bounds("sidebar-group-list:attention:needs-attention")
            .expect("needs-attention group");
        let finished = cx
            .debug_bounds("sidebar-group-list:attention:recently-finished")
            .expect("recently-finished group");
        let idle = cx
            .debug_bounds("sidebar-group-list:attention:idle")
            .expect("idle group");
        assert!(needs.top() < finished.top());
        assert!(finished.top() < idle.top());
        for selector in [
            "chat-status-c-working",
            "chat-status-c-awaiting",
            "chat-status-c-errored",
        ] {
            assert!(cx.debug_bounds(selector).is_some());
        }
        assert!(cx.debug_bounds("chat-space-c-completed").is_some());
        assert!(cx.debug_bounds("chat-space-c-idle").is_some());
        let row = cx.debug_bounds("chat-c-working").expect("attention row");
        assert_eq!(f32::from(row.size.height), DETAILED_CHAT_ROW_HEIGHT);
    }

    #[gpui::test]
    fn detailed_row_hover_truncates_the_title_before_the_actions(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| cx.set_global(Theme::default()));
        let now = Utc::now();
        let state = cx.new(|_| {
            let mut state = AppState::new();
            state.spaces = vec![holt_proto::Space {
                id: "space-a".into(),
                device_id: "d".into(),
                path: "/tmp/alpha".into(),
                name: Some("Alpha".into()),
                git_detected: false,
                git_checked_at: None,
                checkout_id: None,
                created_at: now,
            }];
            let mut unpinned = chat_list_test_chat("c-unpinned");
            unpinned.space_id = Some("space-a".into());
            unpinned.title = Some("A sufficiently long session title to truncate cleanly".into());
            unpinned.created_at = now - chrono::Duration::days(2);
            unpinned.last_message_at = Some(now - chrono::Duration::hours(3));
            unpinned.last_seen_at = Some(now);

            let mut pinned = chat_list_test_chat("c-pinned");
            pinned.space_id = Some("space-a".into());
            pinned.pinned = true;
            pinned.title = Some("Another long pinned session title for reflow checks".into());
            pinned.created_at = now - chrono::Duration::days(1);
            pinned.last_message_at = Some(now - chrono::Duration::minutes(15));
            pinned.last_seen_at = Some(now);

            state.chats = vec![pinned, unpinned];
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
        let (_, cx) = cx.add_window_view(|_, cx| {
            let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
            GroupedSidebarHarness {
                shell: shell.clone(),
                _observe,
            }
        });
        cx.update(|_, cx| cx.set_reduce_motion(true));

        for organization in [
            SidebarOrganization::ByTimeline,
            SidebarOrganization::ByAttention,
        ] {
            shell.update(cx, |shell, cx| {
                shell.settings.sidebar_organization = organization;
                cx.notify();
            });
            cx.run_until_parked();

            for (row_sel, title_sel, pin_sel, archive_sel, menu_sel, pinned_row) in [
                (
                    "chat-c-unpinned",
                    "chat-title-c-unpinned",
                    "chat-pin-c-unpinned",
                    "chat-archive-c-unpinned",
                    "chat-menu-c-unpinned",
                    false,
                ),
                (
                    "chat-c-pinned",
                    "chat-title-c-pinned",
                    "chat-pin-c-pinned",
                    "chat-archive-c-pinned",
                    "chat-menu-c-pinned",
                    true,
                ),
            ] {
                let row = cx.debug_bounds(row_sel).expect("detailed row");
                let title_before = cx.debug_bounds(title_sel).expect("title before hover");
                // Only pinned rows wear the pin at rest; the unpinned one
                // appears with the rest of the quick actions on hover.
                assert_eq!(cx.debug_bounds(pin_sel).is_some(), pinned_row);
                assert!(cx.debug_bounds(menu_sel).is_none());
                // Attention rows used to reserve a fixed 68px tail (plus the
                // pin on pinned rows) even for a short "3h ago"; the title now
                // runs right up to the timestamp.
                if organization == SidebarOrganization::ByAttention {
                    let reserved = if pinned_row { 100.0 } else { 70.0 };
                    assert!(row.right() - title_before.right() < px(reserved));
                }

                cx.simulate_mouse_move(row.center(), None, Default::default());
                cx.run_until_parked();

                let pin = cx.debug_bounds(pin_sel).expect("pin on hover");
                let archive = cx.debug_bounds(archive_sel).expect("archive on hover");
                let menu = cx.debug_bounds(menu_sel).expect("menu on hover");
                let title_after = cx.debug_bounds(title_sel).expect("title on hover");

                // The actions take the timestamp's place in flow, so the title
                // re-truncates with an ellipsis right before them.
                assert!(title_after.right() <= pin.left());
                assert_eq!(archive.left() - pin.right(), px(CHAT_ROW_ACTION_GAP));
                assert_eq!(menu.left() - archive.right(), px(CHAT_ROW_ACTION_GAP));
                assert!(menu.right() <= row.right());

                // Move pointer clear of the sidebar so hover leaves cleanly.
                cx.simulate_mouse_move(
                    gpui::point(row.right() + px(100.0), row.bottom() + px(100.0)),
                    None,
                    Default::default(),
                );
                cx.run_until_parked();
                assert!(cx.debug_bounds(menu_sel).is_none());
                assert_eq!(cx.debug_bounds(title_sel), Some(title_before));
            }
        }
    }

    fn chat_list_test_chat(id: &str) -> holt_proto::Chat {
        holt_proto::Chat {
            id: id.into(),
            device_id: "d".into(),
            title: None,
            title_source: Default::default(),
            title_task_started: false,
            archived: false,
            pinned: false,
            cwd: None,
            branch: None,
            checkout_id: None,
            source_context: None,
            config: None,
            last_message_preview: None,
            last_message_at: None,
            created_at: Utc::now(),
            space_id: None,
            last_seen_at: None,
            room_gen: None,
            compact_before_next_turn: false,
            plan_mode: None,
            worktree: None,
            provider_mode: false,
            routine_run: None,
            goal: None,
        }
    }

    #[test]
    fn sidebar_provider_geometry_reflects_row_hierarchy() {
        assert_eq!(SIDEBAR_ACTIVE_HARNESS_TITLE_GAP, Theme::SPACE_SM);
    }

    #[test]
    fn stale_hover_timers_never_open_a_card_for_a_new_intent() {
        let mut hover = SessionRowHover::default();
        let first = hover.enter("first".into()).unwrap();
        let second = hover.enter("second".into()).unwrap();

        assert!(!hover.show("first", first));
        assert!(!hover.is_visible("first"));
        assert!(!hover.is_visible("second"));
        assert!(hover.show("second", second));
        assert!(hover.is_visible("second"));
        assert!(!hover.show("second", second));
    }

    #[test]
    fn leaving_a_row_cancels_its_pending_card() {
        let mut hover = SessionRowHover::default();
        let generation = hover.enter("first".into()).unwrap();

        assert!(hover.leave("first"));
        assert!(!hover.show("first", generation));
        assert!(!hover.is_visible("first"));
        assert!(!hover.leave("first"));
    }

    #[test]
    fn sidebar_height_change_is_not_a_reorder() {
        let open = keys(&[("first-group", 105.0), ("second-group", 240.0)]);
        let collapsed = keys(&[("first-group", 40.0), ("second-group", 240.0)]);
        assert!(!sidebar_key_order_changed(&open, &collapsed));

        let reordered = keys(&[("second-group", 240.0), ("first-group", 40.0)]);
        assert!(sidebar_key_order_changed(&collapsed, &reordered));
    }

    #[test]
    fn resort_offsets_empty_when_order_unchanged() {
        let order = keys(&[("a", 29.0), ("b", 29.0), ("c", 45.0)]);
        assert!(resort_offsets(&order, &order, 2.0).is_empty());
    }

    #[test]
    fn resort_offsets_activity_moves_row_to_top() {
        // c (bottom, y=62) jumps to top: c glides down-from-above? No — c's
        // old y is 62, new y is 0 → starts +62 below… offset = old - new = +62,
        // painted at +62 decaying to 0 (a glide UP into place). a and b shift
        // down by c's height + gap (31).
        let old = keys(&[("a", 29.0), ("b", 29.0), ("c", 29.0)]);
        let new = keys(&[("c", 29.0), ("a", 29.0), ("b", 29.0)]);
        let offsets = resort_offsets(&old, &new, 2.0);
        assert_eq!(offsets.get("c"), Some(&62.0));
        assert_eq!(offsets.get("a"), Some(&-31.0));
        assert_eq!(offsets.get("b"), Some(&-31.0));
    }

    #[test]
    fn resort_offsets_respect_heights_and_gap() {
        // Tall row (45px) swaps with a short one (29px).
        let old = keys(&[("tall", 45.0), ("short", 29.0)]);
        let new = keys(&[("short", 29.0), ("tall", 45.0)]);
        let offsets = resort_offsets(&old, &new, 2.0);
        // short: old y 47 → new y 0; tall: old y 0 → new y 31.
        assert_eq!(offsets.get("short"), Some(&47.0));
        assert_eq!(offsets.get("tall"), Some(&-31.0));
    }

    #[test]
    fn resort_offsets_ignore_added_and_removed_keys() {
        let old = keys(&[("a", 29.0), ("gone", 29.0), ("b", 29.0)]);
        let new = keys(&[("new", 29.0), ("a", 29.0), ("b", 29.0)]);
        let offsets = resort_offsets(&old, &new, 2.0);
        // "new" has no old position (fades in instead); "gone" just goes.
        assert!(!offsets.contains_key("new"));
        assert!(!offsets.contains_key("gone"));
        // a: old 0 → new 31 (pushed down by the insert); b: 62 → 62 (gone's
        // slot replaced by "new" of equal height — no move, no entry).
        assert_eq!(offsets.get("a"), Some(&-31.0));
        assert_eq!(offsets.get("b"), None);
    }

    #[test]
    fn resort_glide_spec_matches_original() {
        // §1.6: 260ms cubic-bezier(0.22, 1, 0.36, 1).
        assert_eq!(RESORT.duration_ms, 260);
        assert_eq!(RESORT.curve, motion::EASE_RESORT);
    }

    // ---- sidebar manual reorder ----

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|id| id.to_string()).collect()
    }

    #[test]
    fn drop_slot_splits_rows_at_their_midpoints() {
        let heights = [45.0, 61.0, 45.0];
        assert_eq!(row_drop_slot(&heights, 2.0, -10.0), 0);
        assert_eq!(row_drop_slot(&heights, 2.0, 22.0), 0);
        assert_eq!(row_drop_slot(&heights, 2.0, 23.0), 1);
        // Row 1 spans 47..108, midpoint 77.5.
        assert_eq!(row_drop_slot(&heights, 2.0, 77.0), 1);
        assert_eq!(row_drop_slot(&heights, 2.0, 78.0), 2);
        assert_eq!(row_drop_slot(&heights, 2.0, 500.0), 3);
    }

    fn drag_row(
        chat: &str,
        top: f32,
        group: &str,
        group_top: f32,
        group_bottom: f32,
    ) -> SidebarDragRow {
        SidebarDragRow {
            chat_id: chat.to_string(),
            top,
            group: Some(group.to_string()),
            group_top,
            group_bottom,
        }
    }

    #[test]
    fn a_drop_targets_only_the_dragged_rows_own_project() {
        let geometry = vec![
            drag_row("a1", 20.0, "a", 0.0, 100.0),
            drag_row("a2", 56.0, "a", 0.0, 100.0),
            drag_row("b1", 130.0, "b", 110.0, 200.0),
            drag_row("b2", 166.0, "b", 110.0, 200.0),
        ];
        // Inside A: its header, its rows and its fold row all take a slot.
        assert_eq!(sidebar_drop_slot(&geometry, "a1", 0.0, 34.0), Some(0));
        assert_eq!(sidebar_drop_slot(&geometry, "a1", 40.0, 34.0), Some(1));
        assert_eq!(sidebar_drop_slot(&geometry, "a1", 99.0, 34.0), Some(2));
        // Above the first group and below the last are still its edges.
        assert_eq!(sidebar_drop_slot(&geometry, "a1", -10.0, 34.0), Some(0));
        assert_eq!(sidebar_drop_slot(&geometry, "b1", 300.0, 34.0), Some(2));
        // Over B — or the gap above it — no slot and no line; nor above
        // the last group from inside it.
        assert_eq!(sidebar_drop_slot(&geometry, "a1", 110.0, 34.0), None);
        assert_eq!(sidebar_drop_slot(&geometry, "a1", 150.0, 34.0), None);
        assert_eq!(sidebar_drop_slot(&geometry, "a1", 300.0, 34.0), None);
        assert_eq!(sidebar_drop_slot(&geometry, "b1", -10.0, 34.0), None);
        // The dragged row not on screen is no target either.
        assert_eq!(sidebar_drop_slot(&geometry, "gone", 20.0, 34.0), None);
    }

    #[test]
    fn the_drop_line_lands_on_the_row_without_the_lists_top_inset() {
        let geometry = vec![
            drag_row("a1", 24.0, "a", 0.0, 100.0),
            drag_row("a2", 60.0, "a", 0.0, 100.0),
        ];
        // After a2: a2's top + the row height, less the scroller's inset and
        // the line's own one-point lift. Without the inset the line paints
        // four points low, over the row rather than in the gap.
        assert_eq!(
            sidebar_drop_line_y(&geometry, "a1", 2, 34.0),
            Some(60.0 + 34.0 - SIDEBAR_LIST_TOP_INSET - 1.0)
        );
        // Slots that leave the row where it is draw no line.
        assert_eq!(sidebar_drop_line_y(&geometry, "a1", 0, 34.0), None);
        assert_eq!(sidebar_drop_line_y(&geometry, "a1", 1, 34.0), None);
    }

    #[test]
    fn a_group_reorder_keeps_other_groups_where_they_were() {
        let order = ids(&["a1", "a2", "b1", "b2"]);
        let moved = reorder_sidebar_group(order, &ids(&["a1", "a2"]), "a1", 2).unwrap();
        assert_eq!(moved, ids(&["a2", "a1", "b1", "b2"]));
    }

    #[test]
    fn reorder_moves_down_and_up() {
        let list = ids(&["a", "b", "c", "d"]);
        assert_eq!(
            reorder_manual(list.clone(), list.clone(), "a", 3),
            Some(ids(&["b", "c", "a", "d"]))
        );
        assert_eq!(
            reorder_manual(list.clone(), list.clone(), "d", 0),
            Some(ids(&["d", "a", "b", "c"]))
        );
        assert_eq!(
            reorder_manual(list.clone(), list.clone(), "b", 4),
            Some(ids(&["a", "c", "d", "b"]))
        );
    }

    #[test]
    fn reorder_on_either_edge_of_the_row_is_a_no_op() {
        let list = ids(&["a", "b", "c"]);
        assert_eq!(reorder_manual(list.clone(), list.clone(), "b", 1), None);
        assert_eq!(reorder_manual(list.clone(), list.clone(), "b", 2), None);
    }

    #[test]
    fn filtered_reorder_keeps_other_spaces_in_place() {
        // x* belong to another space and are filtered off screen.
        let order = ids(&["a", "x1", "b", "x2", "c"]);
        let visible = ids(&["a", "b", "c"]);
        // c to the top: anchors before a.
        assert_eq!(
            reorder_manual(order.clone(), visible.clone(), "c", 0),
            Some(ids(&["c", "a", "x1", "b", "x2"]))
        );
        // a between b and c: anchors after b.
        assert_eq!(
            reorder_manual(order, visible, "a", 2),
            Some(ids(&["x1", "b", "a", "x2", "c"]))
        );
    }
}
