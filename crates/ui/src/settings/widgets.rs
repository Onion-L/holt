//! Shared scaffolding for the settings pages — consistent 160px page margins
//! (matching the Skills page at rest), section headings, row layout, badges
//! and small buttons, so every page reads as the same product surface
//! (holt settings.agents.tsx / settings.archived.tsx). A few cross-surface
//! controls (the checkbox, segmented control, small icon buttons) live here
//! too, following the same display-only idiom.

use gpui::{AnyElement, SharedString, div, prelude::*, px};

use crate::{
    motion::{self, AnimationExt as _},
    theme::{Theme, ink},
};

/// Shared horizontal margin for Settings pages (matches `SkillsPage` at rest).
/// The settings dialog's content column is narrower than the old full-page
/// route, so the former 160px page margins no longer fit.
pub const PAGE_SIDE_PADDING: f32 = 32.0;
/// Tighter left-pane margin once `SkillsPage` opens its split detail column.
pub const PAGE_SPLIT_SIDE_PADDING: f32 = 24.0;

/// Shared typography for a settings component's title and description. The
/// Shortcuts page established this compact rhythm; list-style settings reuse
/// it instead of drifting by page.
pub const ROW_TITLE_SIZE: f32 = 13.0;
pub const ROW_DESCRIPTION_SIZE: f32 = 12.0;

/// Full-width settings column sharing the Skills page's horizontal margins
/// across every Settings section.
pub fn page_column() -> gpui::Div {
    div()
        .w_full()
        .px(px(PAGE_SIDE_PADDING))
        .pt(px(12.0))
        .pb(px(32.0))
        .flex()
        .flex_col()
}

/// Centered wide column (`max-w-[960px] px-6`) for dense data views like Usage
/// whose 53-week heatmap would clip inside the shared side margins at laptop
/// widths.
pub fn wide_page_column() -> gpui::Div {
    div()
        .w_full()
        .max_w(px(960.0))
        .mx_auto()
        .px(px(24.0))
        .pt(px(12.0))
        .pb(px(32.0))
        .flex()
        .flex_col()
}

/// Page headline row: `flex items-baseline gap-2.5` — `text-base font-semibold`
/// title + `text-[13px]` count sharing a baseline (holt settings.agents.tsx).
pub fn page_header(theme: &Theme, title: &str, count: Option<usize>) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .items_baseline()
        .gap(px(10.0))
        .child(
            div()
                .text_size(crate::typography::ui_rems(16.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.text)
                .child(SharedString::from(title.to_string())),
        )
        .when_some(count, |el, count| {
            el.child(
                div()
                    .text_size(crate::typography::ui_rems(13.0))
                    .text_color(theme.text_muted.opacity(0.7))
                    .child(SharedString::from(format!("{count}"))),
            )
        })
}

/// Subtitle under the headline: `mt-1 text-[13px] text-muted-foreground`.
pub fn page_subtitle(theme: &Theme, copy: impl Into<SharedString>) -> gpui::Div {
    div()
        .mt(px(4.0))
        .text_size(crate::typography::ui_rems(13.0))
        .text_color(theme.text_muted)
        .child(copy.into())
}

/// Small label above a group of controls (`text-[13px] font-medium`) — the
/// "Theme" caption over a picker, not a page headline.
pub fn field_label(theme: &Theme, label: impl Into<SharedString>) -> gpui::Div {
    div()
        .text_size(crate::typography::ui_rems(13.0))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(theme.text)
        .child(label.into())
}

/// Corner radius of the miniature preview frames (the theme-import dialog's
/// scene preview).
///
/// Public because the preview has to round *itself* to this. gpui content masks
/// are axis-aligned rectangles, so `overflow_hidden` on the frame clips to its
/// bounding box and not to its corner radius — a preview that paints its own
/// background will square off the corners and cover the frame's border with it.
pub const OPTION_CARD_RADIUS: f32 = 6.0;

/// A settings row rendered directly on the page — no card, no separators:
/// title + description on the left, the control on the right, with vertical
/// rhythm alone separating the rows.
pub fn flat_row() -> gpui::Div {
    div()
        .w_full()
        .py(px(14.0))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(24.0))
}

/// A compact horizontal list row for settings collections (Skills, MCP,
/// Archived). Caller adds `.id(..)` and any selection/hover wash — gpui
/// panics on a second `.hover(..)`.
pub fn list_row() -> gpui::Div {
    div()
        .w_full()
        .px(px(12.0))
        .py(px(10.0))
        .rounded(px(8.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(12.0))
}

/// The muted description line under a [`flat_row`]'s title.
pub fn row_description(theme: &Theme, copy: impl Into<SharedString>) -> gpui::Div {
    div()
        .text_size(crate::typography::ui_rems(ROW_DESCRIPTION_SIZE))
        .line_height(px(18.0))
        .text_color(theme.text_muted)
        .child(copy.into())
}

/// Section caption above a group's rows ("Notifications", "Web search"):
/// 14px semibold — between the 16px page headline and the 13px row titles,
/// so the group's name reads as a heading and never as another row title.
pub fn section_label(theme: &Theme, label: impl Into<SharedString>) -> gpui::Div {
    div()
        .text_size(crate::typography::ui_rems(14.0))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme.text)
        .child(label.into())
}

/// The identity tile on a row: `size-9 rounded-[10px] border bg-white/[0.03]`
/// around a 16px icon.
pub fn row_tile(theme: &Theme, icon_path: &'static str) -> gpui::Div {
    div()
        .flex_none()
        .size(px(36.0))
        .rounded(px(10.0))
        .border_1()
        .border_color(theme.border)
        .bg(ink(0.03))
        .flex()
        .items_center()
        .justify_center()
        .child(
            crate::icons::icon(icon_path)
                .size(px(16.0))
                .text_color(theme.text_muted),
        )
}

/// Corner radius of a settings card.
pub const CARD_RADIUS: f32 = 12.0;

/// A settings card: the grouped-list surface — rounded, hairline-bordered,
/// one step off the page — holding [`card_row`]s separated by
/// [`card_divider`]s. The clip keeps any row wash inside the rounded
/// silhouette.
pub fn settings_card(theme: &Theme) -> gpui::Div {
    div()
        .w_full()
        .flex()
        .flex_col()
        .rounded(px(CARD_RADIUS))
        .border_1()
        .border_color(theme.border)
        .bg(theme.surface_card)
        .overflow_hidden()
}

/// A row inside a [`settings_card`]: `px-4 py-3 gap-3.5`. The caller adds
/// `.id(..)`, `.items_start()` where a text block outgrows its tile, and any
/// hover wash — gpui panics on a second `.hover(..)`.
pub fn card_row() -> gpui::Div {
    div()
        .w_full()
        .px(px(16.0))
        .py(px(12.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(14.0))
}

/// The detail area under a [`card_row`] — what a row expands to, flush with
/// the row's own inset behind a [`card_divider`]. It carries the padding, so
/// its children bring none of their own.
pub fn card_details() -> gpui::Div {
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .px(px(16.0))
        .py(px(12.0))
}

/// The hairline between two rows of one card, or between a row and its
/// [`card_details`].
pub fn card_divider(theme: &Theme) -> gpui::Div {
    div().flex_none().w_full().h(px(1.0)).bg(theme.border)
}

/// The identity tile on a card row: a 40px rounded square one step lighter
/// than the card, with no border of its own.
pub fn card_tile(theme: &Theme, art: AnyElement) -> gpui::Div {
    div()
        .flex_none()
        .size(px(40.0))
        .rounded(px(10.0))
        .bg(theme.ink(0.05))
        .flex()
        .items_center()
        .justify_center()
        .child(art)
}

/// A filled quiet action for card rows (Connect, Sign in): a 30px fill one
/// step off the card under a hairline, labeled in the page text color. The
/// caller adds `.id(..)`, click, children and its own `.hover(..)` (gpui
/// panics on a second hover).
pub fn card_action(theme: &Theme) -> gpui::Div {
    div()
        .flex_none()
        .h(px(30.0))
        .px(px(12.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .rounded(px(8.0))
        .border_1()
        .border_color(theme.border)
        .bg(theme.ink(0.05))
        .text_size(crate::typography::ui_rems(12.5))
        .text_color(theme.text)
        .cursor_pointer()
}

/// The small muted caption above a card ("Your servers") — quieter than
/// [`section_label`], which heads a page's flat row groups.
pub fn card_caption(theme: &Theme, label: impl Into<SharedString>) -> gpui::Div {
    div()
        .text_size(crate::typography::ui_rems(12.0))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(theme.text_muted)
        .child(label.into())
}

/// Row title. These metrics intentionally match the Shortcuts rows, whose
/// title/description rhythm is the reference for the other settings cards.
pub fn row_title(theme: &Theme, title: impl Into<SharedString>) -> gpui::Div {
    div()
        .min_w_0()
        .truncate()
        .text_size(crate::typography::ui_rems(ROW_TITLE_SIZE))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(theme.text)
        .child(title.into())
}

/// The quiet meta line under a row title: `text-[12px]
/// text-muted-foreground/65` fragments joined by dots.
pub fn meta_line(theme: &Theme, fragments: Vec<AnyElement>) -> gpui::Div {
    let mut line = div()
        .mt(px(Theme::TEXT_STACK_GAP))
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_x(px(8.0))
        .gap_y(px(2.0))
        .text_size(crate::typography::ui_rems(ROW_DESCRIPTION_SIZE))
        .text_color(theme.text_muted.opacity(0.65));
    let mut first = true;
    for fragment in fragments {
        if !first {
            line = line.child(
                div()
                    .text_color(theme.text_muted.opacity(0.3))
                    .child(SharedString::from("·")),
            );
        }
        line = line.child(fragment);
        first = false;
    }
    line
}

/// Right-anchored badge pill: `rounded-full border px-2 py-0.5 text-[10.5px]`.
pub fn badge(theme: &Theme, label: impl Into<SharedString>) -> gpui::Div {
    div()
        .flex_none()
        .px(px(8.0))
        .py(px(2.0))
        .rounded_full()
        .border_1()
        .border_color(theme.border)
        .text_size(crate::typography::ui_rems(10.5))
        .text_color(theme.text_muted)
        .child(label.into())
}

/// Emerald status pill (the Accounts "Active" badge:
/// `bg-emerald-400/[0.12] text-emerald-300/90`).
pub fn badge_active(theme: &Theme, label: impl Into<SharedString>) -> gpui::Div {
    let emerald = theme.success;
    let emerald_text = theme.success_muted; // emerald-300
    div()
        .flex_none()
        .px(px(8.0))
        .py(px(2.0))
        .rounded_full()
        .bg(emerald.opacity(0.12))
        .text_size(crate::typography::ui_rems(10.5))
        .text_color(emerald_text.opacity(0.9))
        .child(label.into())
}

/// Display-only toggle switch (holt branch-picker.tsx `Toggle`): an 18×32
/// pill whose knob slides right and track flips white when on. State is owned
/// by the parent row — the caller adds `.id(..)` and `.on_click(..)`.
pub fn toggle_switch(theme: &Theme, on: bool) -> gpui::Div {
    div()
        .flex_none()
        .w(px(32.0))
        .h(px(18.0))
        .rounded_full()
        .bg(if on { theme.text } else { ink(0.15) })
        .relative()
        .child(
            div()
                .absolute()
                .top(px(2.0))
                .left(px(if on { 16.0 } else { 2.0 }))
                .size(px(14.0))
                .rounded_full()
                .bg(if on { theme.on_solid } else { ink(0.7) }),
        )
}

/// Toggle switch transitioning between two committed states. The outer hit
/// target keeps fixed geometry, so the animation never moves surrounding rows.
pub fn animated_toggle_switch(
    theme: &Theme,
    on: bool,
    animation_key: impl Into<SharedString>,
) -> gpui::Div {
    let animation_key = animation_key.into();
    let from_x = if on { 2.0 } else { 16.0 };
    let to_x = if on { 16.0 } else { 2.0 };
    let from_track = if on { ink(0.15) } else { theme.text };
    let to_track = if on { theme.text } else { ink(0.15) };
    let from_knob = if on { ink(0.7) } else { theme.on_solid };
    let to_knob = if on { theme.on_solid } else { ink(0.7) };
    let knob = div()
        .absolute()
        .top(px(2.0))
        .size(px(14.0))
        .rounded_full()
        .with_animation(
            SharedString::from(format!("{animation_key}-knob")),
            motion::TOGGLE.animation(),
            move |knob, progress| {
                knob.left(px(motion::lerp(from_x, to_x, progress)))
                    .bg(motion::mix(from_knob, to_knob, progress))
            },
        );
    let track = div()
        .w(px(32.0))
        .h(px(18.0))
        .rounded_full()
        .relative()
        .child(knob)
        .with_animation(
            SharedString::from(format!("{animation_key}-track")),
            motion::TOGGLE.animation(),
            move |track, progress| track.bg(motion::mix(from_track, to_track, progress)),
        );
    div().flex_none().w(px(32.0)).h(px(18.0)).child(track)
}

/// Checkbox state for [`checkbox`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckboxState {
    Unchecked,
    Checked,
    /// Some but not all of a group is checked (a select-all header).
    Mixed,
    /// Visible but never clickable (a conflicted status row, a control over
    /// a non-git root).
    Disabled,
}

/// Display-only checkbox: a 14px rounded box,
/// accent-filled with a check glyph when on, dimmed when disabled. State is
/// owned by the parent row — the caller adds `.id(..)` and `.on_click(..)`.
pub fn checkbox(theme: &Theme, state: CheckboxState) -> gpui::Div {
    let mut box_el = div()
        .flex_none()
        .size(px(14.0))
        .rounded(px(4.0))
        .border_1()
        .flex()
        .items_center()
        .justify_center();
    box_el = match state {
        CheckboxState::Checked | CheckboxState::Mixed => {
            box_el.bg(theme.accent).border_color(theme.accent)
        }
        _ => box_el.border_color(theme.border_strong).bg(ink(0.02)),
    };
    if state == CheckboxState::Checked {
        box_el = box_el.child(
            crate::icons::icon(crate::icons::CHECK)
                .size(px(10.0))
                .text_color(theme.on_solid),
        );
    }
    if state == CheckboxState::Mixed {
        box_el = box_el.child(
            div()
                .w(px(8.0))
                .h(px(1.5))
                .rounded_full()
                .bg(theme.on_solid),
        );
    }
    if state == CheckboxState::Disabled {
        box_el = box_el.opacity(0.4);
    }
    box_el
}

/// A bordered pill holding mutually exclusive switch segments (the usage
/// page's range/breakdown switchers and the Markdown file viewer's
/// Source | Preview toggle). Returns a plain `Div` so callers can attach
/// `.id(..)` when they need one.
pub fn segmented_control(theme: &Theme, children: Vec<AnyElement>) -> gpui::Div {
    div()
        .flex_none()
        .h(px(26.0))
        .px(px(2.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(2.0))
        .rounded(px(7.0))
        .border_1()
        .border_color(theme.border)
        .bg(theme.ink(0.03))
        .children(children)
}

/// One option inside a [`segmented_control`]: the active segment carries a
/// wash fill and medium weight; inactive segments are quiet switches that
/// wash and brighten on hover.
///
/// The caller attaches `.debug_selector(..)` and `.on_click(..)` on inactive
/// segments as needed, and must not add another `.hover(..)` (gpui panics on
/// a second hover).
pub fn segment(
    theme: &Theme,
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    active: bool,
) -> gpui::Stateful<gpui::Div> {
    let mut chip = div()
        .id(id.into())
        .flex_none()
        .h(px(20.0))
        .px(px(8.0))
        .flex()
        .items_center()
        .rounded(px(5.0))
        .text_size(crate::typography::ui_rems(11.5))
        .font_weight(if active {
            gpui::FontWeight::MEDIUM
        } else {
            gpui::FontWeight::NORMAL
        })
        .text_color(if active { theme.text } else { theme.text_muted });
    if active {
        chip = chip.bg(theme.wash(0.10));
    } else {
        let hover_bg = theme.wash(0.06);
        let hover_text = theme.text;
        chip = chip
            .cursor_pointer()
            .hover(move |state| state.bg(hover_bg).text_color(hover_text));
    }
    chip.child(label.into())
}

/// Shared height for flat settings row controls (dropdown triggers, key
/// fields), matching the General page's right-hand control column.
pub const CONTROL_HEIGHT: f32 = 32.0;

/// Display-only shell for a settings-row dropdown trigger (`h-[32px] px-2.5
/// rounded-[6px]`, quiet `ink(0.05)` fill that deepens to `ink(0.09)` while
/// open and washes to `ink(0.07)` on hover when closed).
///
/// The caller chains `.id(..)` (plus `.debug_selector(..)`, `.track_focus(..)`,
/// event listeners, children, and `popover::anchored_menu_below(..)`) and must
/// not add another `.hover(..)` (gpui panics on a second hover).
pub fn dropdown_trigger(theme: &Theme, width: f32, open: bool) -> gpui::Div {
    let hover_bg = theme.ink(0.07);
    div()
        .relative()
        .flex_none()
        .w(px(width))
        .h(px(CONTROL_HEIGHT))
        .px(px(10.0))
        .rounded(px(Theme::CONTROL_RADIUS))
        .bg(if open {
            theme.ink(0.09)
        } else {
            theme.ink(0.05)
        })
        .when(!open, |el| el.hover(move |style| style.bg(hover_bg)))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .cursor_pointer()
}

/// A small quiet ghost action (`rounded-lg px-2.5 py-1.5 text-[12px]
/// text-muted-foreground`). Caller adds id + click + leading icon child AND
/// its own `.hover(..)` — gpui panics on a second hover, and the pages vary
/// it (reveal opacity, 4% vs 6% washes).
pub fn ghost_action(theme: &Theme) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .rounded(px(8.0))
        .px(px(10.0))
        .py(px(6.0))
        .text_size(crate::typography::ui_rems(12.0))
        .text_color(theme.text_muted)
        .cursor_pointer()
}

/// The default ghost-action hover wash (`hover:bg-white/[0.06]
/// hover:text-foreground`).
pub fn ghost_hover(theme: &Theme, s: gpui::StyleRefinement) -> gpui::StyleRefinement {
    s.bg(ink(0.06)).text_color(theme.text)
}

/// A compact quiet text button (`h-[28px] px-2.5 rounded-[6px] text-[12.5px]
/// text-muted-foreground`) — fixed-height counterpart to [`ghost_action`],
/// which sizes itself by vertical padding at `12px` for inline icon actions.
/// Caller adds id + click + its own `.hover(..)` (gpui panics on a second
/// hover, and armed actions keep their tone without brightening to `theme.text`).
pub fn quiet_text_button(theme: &Theme) -> gpui::Div {
    div()
        .h(px(28.0))
        .px(px(10.0))
        .flex()
        .items_center()
        .rounded(px(Theme::CONTROL_RADIUS))
        .cursor_pointer()
        .text_size(crate::typography::ui_rems(12.5))
        .text_color(theme.text_muted)
}

/// A compact outlined quiet action chip (`h-[28px] px-2.5 rounded-[6px]
/// border text-[12px] text-muted-foreground`) — supports either plain text
/// or a leading icon + label. Caller adds `.id(..)`, click handler, children,
/// and its own `.hover(..)` (gpui panics on a second hover, and pages vary
/// the hover wash across neutral and destructive actions).
pub fn outlined_action(theme: &Theme) -> gpui::Div {
    div()
        .flex_none()
        .h(px(28.0))
        .px(px(10.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .rounded(px(Theme::CONTROL_RADIUS))
        .border_1()
        .border_color(theme.border)
        .text_size(crate::typography::ui_rems(12.0))
        .text_color(theme.text_muted)
        .cursor_pointer()
}

/// Outlined 28px action button built on [`outlined_action`] for centered
/// failed, retry, and empty-state surfaces (image viewer, file surface/viewer,
/// Turn review, Usage error state). Uses `theme.text` and `theme.element_hover`
/// so every state-surface action shares one geometry and hover wash. Caller
/// attaches `.debug_selector(..)`, accessibility attributes, `.on_click(..)`,
/// and label/icon children, and must not add another `.hover(..)` (gpui panics
/// on a second hover).
pub fn state_action_button(
    id: impl Into<gpui::ElementId>,
    theme: &Theme,
) -> gpui::Stateful<gpui::Div> {
    let hover_bg = theme.element_hover;
    outlined_action(theme)
        .id(id)
        .text_color(theme.text)
        .hover(move |s| s.bg(hover_bg))
}

/// Shared square hit box for compact toolbar and floating icon buttons (canvas
/// controls, image toolbar chips, Changes header toggles, terminal tools).
pub const SMALL_ICON_BUTTON_SIZE: f32 = 26.0;

/// Display-only frame for a compact square icon button (`26px`,
/// [`Theme::CONTROL_RADIUS`], centered, pointer cursor). Omits `.hover(..)` so
/// callers with custom hover transitions or wider text variants (image zoom
/// chips, animated header toggles) can supply their own without triggering
/// gpui's duplicate-hover panic.
pub fn small_icon_button_frame(id: impl Into<gpui::ElementId>) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex_none()
        .size(px(SMALL_ICON_BUTTON_SIZE))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(Theme::CONTROL_RADIUS))
        .cursor_pointer()
}

/// Standard compact square icon button built on [`small_icon_button_frame`]:
/// `theme.element_hover` wash, a 14px muted icon that brightens to
/// `theme.text` on hover, and a [`crate::popover::TextTooltip`]. Caller adds
/// `.debug_selector(..)` and `.on_click(..)`, and must not add another
/// `.hover(..)` (gpui panics on a second hover).
pub fn small_icon_button(
    id: SharedString,
    icon_path: &'static str,
    tooltip: SharedString,
    theme: &Theme,
) -> gpui::Stateful<gpui::Div> {
    let hover_bg = theme.element_hover;
    let hover_fg = theme.text;
    small_icon_button_frame(id.clone())
        .group(id.clone())
        .hover(move |s| s.bg(hover_bg))
        .tooltip(move |_, cx| {
            cx.new(|_| crate::popover::TextTooltip(tooltip.clone()))
                .into()
        })
        .child(
            crate::icons::icon(icon_path)
                .size(px(14.0))
                .text_color(theme.text_muted)
                .group_hover(id, move |s| s.text_color(hover_fg)),
        )
}

/// The dismissible red error strip (`flex items-start gap-2 rounded-xl border
/// border-red-400/20 bg-red-400/[0.06] text-red-300/90` with a leading
/// `DangerTriangle mt-0.5 size-4`).
pub fn error_strip(theme: &Theme, message: impl Into<SharedString>) -> gpui::Div {
    let red = theme.danger; // red-400
    let red_text = theme.danger_muted; // red-300
    div()
        .mt(px(16.0))
        .px(px(16.0))
        .py(px(12.0))
        .rounded(px(12.0))
        .border_1()
        .border_color(red.opacity(0.2))
        .bg(red.opacity(0.06))
        .text_size(crate::typography::ui_rems(12.5))
        .text_color(red_text.opacity(0.9))
        .flex()
        .flex_row()
        .items_start()
        .gap(px(8.0))
        .child(
            div().flex_none().mt(px(2.0)).child(
                crate::icons::icon(crate::icons::DANGER_TRIANGLE)
                    .size(px(16.0))
                    .text_color(red_text.opacity(0.9)),
            ),
        )
        .child(div().min_w_0().child(message.into()))
}

/// The amber warning strip (`flex items-start gap-2 border-amber-400/20
/// bg-amber-400/[0.06] text-amber-200/90` with a leading `DangerTriangle
/// mt-0.5 size-3.5`).
pub fn warning_strip(theme: &Theme, message: impl Into<SharedString>) -> gpui::Div {
    let amber = theme.warning; // amber-400
    let amber_text = theme.warning_muted; // amber-200
    div()
        .mt(px(8.0))
        .px(px(16.0))
        .py(px(10.0))
        .rounded(px(12.0))
        .border_1()
        .border_color(amber.opacity(0.2))
        .bg(amber.opacity(0.06))
        .text_size(crate::typography::ui_rems(12.0))
        .text_color(amber_text.opacity(0.9))
        .flex()
        .flex_row()
        .items_start()
        .gap(px(8.0))
        .child(
            div().flex_none().mt(px(2.0)).child(
                crate::icons::icon(crate::icons::DANGER_TRIANGLE)
                    .size(px(14.0))
                    .text_color(amber_text.opacity(0.9)),
            ),
        )
        .child(div().min_w_0().child(message.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ColumnHarness;

    impl gpui::Render for ColumnHarness {
        fn render(
            &mut self,
            _window: &mut gpui::Window,
            _cx: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            div()
                .size_full()
                .debug_selector(|| "settings-outer".into())
                .child(
                    page_column().child(div().w_full().debug_selector(|| "settings-inner".into())),
                )
        }
    }

    #[gpui::test]
    fn page_column_keeps_skills_horizontal_margins(cx: &mut gpui::TestAppContext) {
        let (_, visual) = cx.add_window_view(|_, _| ColumnHarness);
        visual.simulate_resize(gpui::size(px(1100.0), px(700.0)));
        visual.run_until_parked();

        let outer = visual.debug_bounds("settings-outer").unwrap();
        let inner = visual.debug_bounds("settings-inner").unwrap();
        assert_eq!(inner.left() - outer.left(), px(PAGE_SIDE_PADDING));
        assert_eq!(outer.right() - inner.right(), px(PAGE_SIDE_PADDING));
    }
}
