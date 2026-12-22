//! Chat Controls: one non-modal, top-right surface for the selected Chat's
//! live Mode, Goal, Todo, Changes and Background state.
//!
//! The panel stacks hairline-separated zones — the checkout's Changes,
//! the chat's Background work and tasks, then the conversation's own state (Mode, Goal,
//! Todo) — and drops a zone that has nothing to show.
//!
//! The persisted preference controls only explicit open/close choices. Live
//! state never opens the panel, and temporary sidebar/right-pane/narrow-layout
//! avoidance is derived at render time without writing settings. The old
//! independent state card and Todo capsule have no rendering path.
//!
//! Chat Controls are offered only while the sidebar is collapsed: with the
//! chat list out on the left the panel hides and its Titlebar icon goes with
//! it, so neither competes with the conversation for what the sidebar leaves
//! (user request).
//!
//! The panel never covers the conversation: while it shows, the transcript
//! and the composer dock give up its width at the column's right edge (see
//! [`Shell::chat_controls_inset_target`]).
//!
//! This file keeps the entry, visibility, layout and zone assembly. The
//! zones live beside it: the checkout's Changes state and the panel-owned
//! `WatchCheckoutDiffs` subscription in `changes.rs`, the Background rows
//! and their process actions in `background.rs`, and the chat-state zones
//! in `goal.rs`, `mode.rs` and `todo.rs`. Two cross-module rules live here
//! because every frame passes through [`Shell::render_chat_controls`]: a
//! chat switch retires the previous chat's armed Goal Resume before any
//! early return, and every early return drops the Changes subscription.
//! The Background watch belongs to `AppState` and outlives the panel, so
//! the panel never starts or stops it.

use std::borrow::Cow;
use std::time::Duration;

use gpui::{AnyElement, App, Context, IntoElement, SharedString, Window, div, prelude::*, px};
use holt_proto::Chat;
use holt_rpc::methods;

use super::panes::{WidthTween, conversation_width};
use super::todo_list::{self, TodoList, TodoProgress};
use super::{Route, Shell, header_icon_button};
use crate::goal::LoopPhase;
use crate::i18n::t;
use crate::motion::{self, AnimationExt as _};
use crate::settings::CHAT_PANEL_MIN;
use crate::theme::Theme;

mod background;
mod changes;
mod goal;
mod mode;
mod todo;

pub(super) use background::BG_ROW_GAP;
pub(crate) use background::WorkflowStopArm;
use changes::chat_space_git;
pub(crate) use goal::GoalResumeArm;
use mode::mode_control_for;

const PANEL_WIDTH: f32 = 280.0;
/// The panel's gutter from the conversation column's right edge. The content
/// it pushes aside gives up the panel's width plus this margin.
pub(super) const PANEL_SIDE_MARGIN: f32 = 14.0;
/// The narrowest useful panel. A conversation that cannot spare this beside
/// `CHAT_PANEL_MIN` hides the panel (temporarily) instead of squeezing the
/// content under its floor.
const MIN_PANEL_WIDTH: f32 = 180.0;
const PANEL_MAX_BODY_HEIGHT: f32 = 480.0;
/// Vertical space the panel body does not get: the window chrome band, the
/// notice stack's top gap, the panel border, and a bottom margin that keeps
/// the panel clear of the composer.
const PANEL_VERTICAL_CHROME: f32 = 74.0;
/// A zone rule's inset from the panel edge: the sections' horizontal
/// padding, so the rule starts where their content does.
const ZONE_RULE_INSET: f32 = 12.0;
/// Ink of the rule between two zones; the rule between the sections one
/// zone stacks is lighter, so a zone reads as the stronger grouping.
const ZONE_RULE_ALPHA: f32 = 0.12;
const SECTION_RULE_ALPHA: f32 = 0.06;
/// Minimum rows kept unclipped when another section overflows on a normal window.
pub(super) const SCROLL_LIST_FLOOR_ROWS: usize = 3;
/// Below this body budget, floors relax to 0 so tight windows never clip headers.
pub(super) const MIN_BODY_FOR_LIST_FLOOR: f32 = 240.0;

fn controls_chrome(theme: &Theme) -> gpui::Div {
    div()
        .block_mouse_except_scroll()
        .overflow_hidden()
        .rounded(px(crate::popover::CARD_RADIUS))
        .border_1()
        .border_color(theme.border)
        .bg(if theme.is_frost() {
            theme.input_glass_bg()
        } else {
            theme.surface_overlay
        })
        .when(!theme.is_frost(), |el| el.shadow_lg())
}

/// The 1px rule that separates two zones, or — lighter — the sections one
/// zone stacks. It is inset to the sections' own padding so it spans their
/// content, not the panel's edge.
fn zone_rule(theme: &Theme, alpha: f32) -> AnyElement {
    div()
        .mx(px(ZONE_RULE_INSET))
        .h(px(1.0))
        .flex_none()
        .bg(theme.hairline(alpha))
        .into_any_element()
}

/// One zone of the panel: its stacked sections, a [`zone_rule`] between
/// them. `zone` names the group's debug selector.
fn chat_controls_zone(zone: &'static str, sections: Vec<AnyElement>, theme: &Theme) -> AnyElement {
    let container = div()
        .debug_selector(move || format!("chat-controls-zone-{zone}"))
        .w_full()
        .flex()
        .flex_col()
        .children(
            sections
                .into_iter()
                .enumerate()
                .flat_map(|(index, section)| {
                    // Sections stacked in one zone are closer kin than two zones,
                    // so their rule is lighter than a zone's.
                    (index > 0)
                        .then(|| zone_rule(theme, SECTION_RULE_ALPHA))
                        .into_iter()
                        .chain(std::iter::once(section))
                        .collect::<Vec<_>>()
                }),
        );
    if zone == "changes" {
        container.flex_none().into_any_element()
    } else {
        container.flex_initial().min_h_0().into_any_element()
    }
}

/// Inner scroll viewport shared by Background and Todo lists so only the
/// overflowing list scrolls while panel headers and fixed sections stay pinned.
pub(super) fn scrollable_section_list(
    id: &'static str,
    min_h: f32,
    scroll: &gpui::ScrollHandle,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .debug_selector(move || id.into())
        .w_full()
        .flex_initial()
        .min_h(px(min_h))
        .overflow_y_scroll()
        .track_scroll(scroll)
        .occlude()
        .flex()
        .flex_col()
}

fn fade_controls(el: gpui::Stateful<gpui::Div>, id: &'static str) -> AnyElement {
    let faded = el.with_animation(id, motion::FADE_QUICK.animation(), |el, progress| {
        el.opacity(progress)
    });
    crate::layer::glass_layer(faded).into_any_element()
}

/// Temporary avoidance is a pure layout decision. In particular, an open
/// right pane or a takeover never rewrites the device preference. The panel
/// shows while the right pane is closed, and where it fits beside a
/// conversation of at least `CHAT_PANEL_MIN`. The left sidebar does not
/// enter this.
fn chat_controls_panel_expanded(
    preference: bool,
    takeover: bool,
    right_pane_closed: bool,
    chat_width: f32,
) -> bool {
    preference && !takeover && right_pane_closed && chat_width >= CHAT_PANEL_MIN + MIN_PANEL_WIDTH
}

/// The panel's width: the full 280px while the conversation can spare it,
/// narrowing to `MIN_PANEL_WIDTH` as the column shrinks, so the content it
/// pushes aside never drops under `CHAT_PANEL_MIN`.
fn chat_controls_panel_width(chat_width: f32) -> f32 {
    PANEL_WIDTH.min(chat_width - CHAT_PANEL_MIN)
}

fn chat_controls_body_max_height(viewport_height: f32) -> f32 {
    (viewport_height - PANEL_VERTICAL_CHROME).clamp(120.0, PANEL_MAX_BODY_HEIGHT)
}

#[derive(Debug, Clone, Copy)]
struct PanelLayout {
    width: f32,
    body_max_height: f32,
}

fn panel_layout(chat_width: f32, viewport_height: f32) -> PanelLayout {
    PanelLayout {
        width: chat_controls_panel_width(chat_width),
        body_max_height: chat_controls_body_max_height(viewport_height),
    }
}

impl Shell {
    /// The conversation column between the panel's gutters.
    fn chat_controls_width(&self, viewport_width: f32, cx: &App) -> f32 {
        conversation_width(viewport_width, self.sidebar_target(), self.right_target(cx))
            - 2.0 * PANEL_SIDE_MARGIN
    }

    /// The width the conversation content gives up while the panel shows —
    /// the panel plus its side margin — so the transcript and the composer
    /// dock narrow and shift left instead of scrolling under the panel.
    /// Zero whenever `render_chat_controls` renders nothing.
    fn chat_controls_inset_target(&self, cx: &App) -> f32 {
        if !matches!(self.route, Route::Chat)
            || self.state.read(cx).selected_chat_row().is_none()
            || !self.chat_controls_panel_visible(self.viewport_width, cx)
        {
            return 0.0;
        }
        chat_controls_panel_width(self.chat_controls_width(self.viewport_width, cx))
            + PANEL_SIDE_MARGIN
    }

    /// The inset to lay the conversation out with this frame. A flip of the
    /// panel's visibility — the Titlebar icon, or a temporary avoidance
    /// coming or going — tweens from the inset on screen, so the transcript
    /// and the composer slide aside instead of jumping; in between, a window
    /// resize tracks the column's width exactly. Arriving on a Chat view
    /// (the first frame, a route swap, a first selection) settles straight
    /// onto the target: a view that is just mounting never replays the
    /// opening.
    pub(super) fn chat_controls_inset_now(&mut self, cx: &App) -> f32 {
        let target = self.chat_controls_inset_target(cx);
        let visible = target > 0.0;
        // Without a Chat view to lay out (another route, or no selected
        // Chat) nothing on screen can animate: forget the last state, so
        // arriving on one reads as a first frame.
        if !matches!(self.route, Route::Chat) || self.state.read(cx).selected_chat_row().is_none() {
            self.chat_controls_inset_visible = None;
            self.chat_controls_inset_tween = None;
            return target;
        }
        let Some(previous) = self.chat_controls_inset_visible else {
            self.chat_controls_inset_visible = Some(visible);
            self.chat_controls_inset_tween = None;
            return target;
        };
        if previous != visible {
            self.chat_controls_inset_visible = Some(visible);
            // From the inset the last frame laid out, mid-flight included.
            // Evaluating the old tween first would hand back the new target
            // (absent or finished), and a tween from the target to itself
            // lands without moving anything.
            self.chat_controls_inset_tween =
                Some(WidthTween::new(self.chat_controls_inset, target));
        }
        self.eval_tween(self.chat_controls_inset_tween, target)
    }

    /// Chat Controls are offered while the right pane is closed. An open
    /// right pane hides the panel and the Titlebar icon together — a
    /// temporary avoidance like takeover, the saved open preference
    /// untouched. The left sidebar does not. The icon's gate and the
    /// panel's visibility calculation both read this.
    pub(super) fn chat_controls_available(&self, cx: &App) -> bool {
        !self.right_pane_open(cx)
    }

    /// The Titlebar highlight and the conversation overlay must agree when
    /// the sidebar, a takeover or a narrow layout temporarily hides an
    /// explicitly opened panel.
    fn chat_controls_panel_visible(&self, viewport_width: f32, cx: &App) -> bool {
        chat_controls_panel_expanded(
            self.settings.state_card_expanded,
            self.right_pane_expanded,
            self.chat_controls_available(cx),
            self.chat_controls_width(viewport_width, cx),
        )
    }

    /// The selected Chat's only closed-state surface: a Titlebar icon, drawn
    /// only while Chat Controls are offered
    /// ([`Self::chat_controls_available`]). Live Mode/Goal/Todo values stay
    /// inside the panel rather than becoming a second status card in either
    /// the Titlebar or the conversation column.
    pub(super) fn render_chat_controls_trigger(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let panel_visible = self.chat_controls_panel_visible(self.viewport_width, cx);
        let tooltip: SharedString = t!("chat_controls.title").into();
        header_icon_button(
            "chat-controls-trigger",
            crate::icons::TUNING,
            theme,
            cx.listener(|this, _, _, cx| {
                let expanded = !this.settings.state_card_expanded;
                this.set_chat_controls_expanded(expanded, cx);
            }),
        )
        .role(gpui::Role::Button)
        .aria_label(tooltip.clone())
        .debug_selector(|| "chat-controls-trigger".into())
        .when(panel_visible, |el| el.bg(theme.glass_hover()))
        .tooltip(move |_, cx| {
            cx.new(|_| crate::popover::TextTooltip(tooltip.clone()))
                .into()
        })
        .into_any_element()
    }

    /// The selected Chat's non-modal panel. New Chat, other routes, a closed
    /// preference and temporary layout avoidance all return no conversation
    /// surface before reading Composer drafts or Transcript state. Every
    /// early exit also drops the Changes summary's watch — the panel going
    /// away stops the subscription (its `SubscriberGuard` is what stops the
    /// engine's shared watcher), and no stale summary survives to reappear.
    pub(super) fn render_chat_controls(
        &mut self,
        theme: &Theme,
        viewport: gpui::Size<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        // Ahead of every early return below: the Goal section only renders
        // under a goal, so this is the one place each frame passes.
        let selected = self.state.read(cx).selected_chat.clone();
        self.clear_goal_resume_arm_on_chat_switch(selected.as_deref());
        if !matches!(self.route, Route::Chat) {
            self.stop_chat_controls_watch();
            return None;
        }
        if !self.chat_controls_panel_visible(f32::from(viewport.width), cx) {
            self.stop_chat_controls_watch();
            return None;
        }
        let loaded = {
            let state = self.state.read(cx);
            state.selected_chat_row().map(|chat| {
                (
                    chat.clone(),
                    crate::goal::loop_phase(state),
                    todo_list::current_todo(&state.transcript),
                    chat_space_git(chat, state),
                )
            })
        };
        let Some((chat, phase, todo, space_git)) = loaded else {
            self.stop_chat_controls_watch();
            return None;
        };
        // The summary's subscription rides the visible path: armed only
        // while a git-detected chat is selected with the panel showing.
        if space_git == Some(true) {
            self.ensure_chat_controls_watch(cx);
        } else {
            self.stop_chat_controls_watch();
        }
        let chat_width = self.chat_controls_width(f32::from(viewport.width), cx);
        Some(self.chat_controls_panel(
            &chat,
            phase,
            todo.as_ref(),
            panel_layout(chat_width, f32::from(viewport.height)),
            theme,
            cx,
        ))
    }

    fn chat_controls_panel(
        &mut self,
        chat: &Chat,
        phase: Option<LoopPhase>,
        todo: Option<&TodoList>,
        layout: PanelLayout,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // The zones, top to bottom: the checkout's Changes, the chat's
        // Background work, its side chats and continued records, then the
        // conversation's own state (Mode, Goal, Todo). An empty zone is
        // not rendered and leaves no rule behind.
        let space_git = {
            let state = self.state.read(cx);
            chat_space_git(chat, state)
        };
        // The Changes summary shows whenever a chat is selected (its own
        // state machine covers non-Git / loading / unavailable); Background
        // hides entirely when the selected chat owns no rows.
        let mut zones: Vec<(&'static str, Vec<AnyElement>)> = Vec::new();
        zones.push((
            "changes",
            vec![self.chat_controls_changes_section(chat, space_git, theme, cx)],
        ));
        if let Some(background) =
            self.chat_controls_background_section(layout.body_max_height, theme, cx)
        {
            zones.push(("background", vec![background]));
        }
        // The chat's side chats and continued records (dynamic-orchestration
        // task 15): the persistent entry the header's badge counts come
        // from. Hidden until the engine answers for the root's list.
        if let Some(tasks) = self.chat_controls_tasks_section(layout.body_max_height, theme, cx) {
            zones.push(("tasks", vec![tasks]));
        }
        // Mode and a Goal never share a chat — the engine refuses a goal
        // under Plan / Provider Mode — but a Todo list may sit under either,
        // so this zone stacks at most two of the three, Mode or Goal above
        // Todo.
        let mut chat_state = Vec::new();
        if let Some(mode) = mode_control_for(chat) {
            chat_state.push(self.chat_controls_mode_section(mode, theme, cx));
        }
        if let Some(goal) = chat.goal.as_ref() {
            chat_state.push(self.chat_controls_goal_section(goal, phase, theme, cx));
        }
        if let Some(todo) = todo {
            chat_state.push(self.chat_controls_todo_section(
                todo,
                layout.body_max_height,
                theme,
                cx,
            ));
        }
        if !chat_state.is_empty() {
            zones.push(("state", chat_state));
        }
        let rows = zones
            .into_iter()
            .enumerate()
            .flat_map(|(index, (zone, sections))| {
                let group = chat_controls_zone(zone, sections, theme);
                (index > 0)
                    .then(|| zone_rule(theme, ZONE_RULE_ALPHA))
                    .into_iter()
                    .chain(std::iter::once(group))
                    .collect::<Vec<_>>()
            });
        // No title bar: the Titlebar icon that opens the panel is its only
        // label, so the first zone starts at the panel's top edge. Fixed
        // sections stay pinned while overflowing lists (Background / Todo)
        // scroll inside their own viewports.
        let body = div()
            .id("chat-controls-body")
            .debug_selector(|| "chat-controls-body".into())
            .w_full()
            .max_h(px(layout.body_max_height))
            .overflow_hidden()
            .occlude()
            .flex()
            .flex_col()
            .children(rows);
        let panel = controls_chrome(theme)
            .id("chat-controls-panel")
            .debug_selector(|| "chat-controls-panel".into())
            .w(px(layout.width))
            .flex()
            .flex_col()
            .child(body);
        fade_controls(panel, "chat-controls-panel")
    }

    /// Explicit Titlebar trigger/panel close actions are the only writers of
    /// this preference.
    fn set_chat_controls_expanded(&mut self, expanded: bool, cx: &mut Context<Self>) {
        self.settings.state_card_expanded = expanded;
        crate::settings::update(crate::settings::SavePolicy::Immediate, cx, move |current| {
            current.state_card_expanded = expanded;
        });
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Constructors, drivers and mock engines shared by more than one test
    /// file of this module.
    pub(super) mod common;
    /// Panel-level tests: scope, preference, titlebar trigger, zone
    /// stacking, layout avoidance, the conversation inset, scrolling, the
    /// subscriptions against the panel's visibility, and the zones
    /// coexisting in one panel.
    mod panel;
}
