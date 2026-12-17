//! Chat Controls: one non-modal, top-right surface for the selected Chat's
//! live Mode, Goal, Todo, Changes and Background state.
//!
//! The panel stacks three hairline-separated zones — the checkout's Changes,
//! the chat's Background work, then the conversation's own state (Mode, Goal,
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

use std::borrow::Cow;
use std::time::Duration;

use gpui::{AnyElement, App, Context, IntoElement, SharedString, Window, div, prelude::*, px};
use holt_proto::{Chat, ChatGoalState, CheckoutDiff, GoalStatus};
use holt_rpc::background::{BackgroundProcessKind, BackgroundProcessStatus};
use holt_rpc::methods;

use super::panes::{WidthTween, conversation_width};
use super::right_pane::RightSurface;
use super::todo_list::{self, TodoList, TodoProgress};
use super::{Route, Shell, header_icon_button};
use crate::changes::{apply_diff_frame, resolve_diff};
use crate::goal::LoopPhase;
use crate::i18n::t;
use crate::motion::{self, AnimationExt as _};
use crate::settings::CHAT_PANEL_MIN;
use crate::theme::Theme;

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
/// The Changes section's horizontal padding — how far its row sits from the
/// panel edge — and the row's own, either side of its content. The title
/// sits [`CHANGES_TITLE_INDENT`] further in than the row.
const CHANGES_SECTION_PADDING: f32 = 10.0;
const CHANGES_ROW_PADDING: f32 = 8.0;
const CHANGES_TITLE_INDENT: f32 = 7.0;
/// The Changes row on one line: its height, and the line box inside it. The
/// padding above and below the box is half their difference.
const CHANGES_ROW_HEIGHT: f32 = 28.0;
const CHANGES_ROW_LINE_HEIGHT: f32 = 18.0;
const BG_ROW_HEIGHT: f32 = 28.0;
pub(super) const BG_ROW_GAP: f32 = 6.0;
const TODO_ROW_MIN_HEIGHT: f32 = 24.0;
/// Minimum rows kept unclipped when another section overflows on a normal window.
pub(super) const SCROLL_LIST_FLOOR_ROWS: usize = 3;
/// Below this body budget, floors relax to 0 so tight windows never clip headers.
pub(super) const MIN_BODY_FOR_LIST_FLOOR: f32 = 240.0;

/// What the Mode section shows and does for one active mode. Plan wins when
/// both flags are somehow set; the engine keeps them mutually exclusive.
#[derive(Debug, Clone)]
struct ModeControl {
    icon: &'static str,
    name: Cow<'static, str>,
    status: Cow<'static, str>,
    blurb: Cow<'static, str>,
    tooltip: Cow<'static, str>,
    method: &'static str,
}

fn mode_control_for(chat: &Chat) -> Option<ModeControl> {
    if let Some(plan) = chat.plan_mode.as_ref() {
        return Some(ModeControl {
            icon: crate::icons::CHECKLIST,
            name: t!("sidebar_spaces.state_card.plan_name"),
            status: t!("sidebar_spaces.state_card.plan_status"),
            blurb: t!(
                "sidebar_spaces.state_card.plan_blurb",
                mode = crate::pickers::mode_label(plan.entry_permission_mode)
            ),
            tooltip: t!("sidebar_spaces.state_card.plan_leave_tooltip"),
            method: methods::EXIT_PLAN_MODE,
        });
    }
    if chat.provider_mode {
        return Some(ModeControl {
            icon: crate::icons::CLOUD,
            name: t!("sidebar_spaces.state_card.provider_name"),
            status: t!("sidebar_spaces.state_card.provider_status"),
            blurb: t!("sidebar_spaces.state_card.provider_blurb"),
            tooltip: t!("sidebar_spaces.state_card.provider_leave_tooltip"),
            method: methods::EXIT_PROVIDER_MODE,
        });
    }
    None
}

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

fn todo_count_label(progress: TodoProgress) -> SharedString {
    if progress.all_cancelled {
        t!("chat_controls.all_cancelled").into()
    } else {
        format!("{}/{}", progress.done, progress.total).into()
    }
}

/// The Changes summary's explicit state. Nothing unknown ever reads as
/// "clean": no frame, a failed subscription, a non-Git folder, or an
/// inaccessible directory is a named state of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ChangesSummary {
    /// The chat's space row says the folder is not a repository — nothing
    /// to watch, no clickable entry.
    NotGit,
    /// Subscribed but the opening snapshot has not landed yet — or the
    /// chat's space row itself has not arrived from the watch (a git chat
    /// must not flash "not a repository" during startup).
    Loading,
    /// The opening snapshot arrived without this chat's checkout: the
    /// watcher skips checkouts it cannot read (`git_watch.rs` snapshot_all),
    /// so an inaccessible folder or one outside every watched git root
    /// lands here — never clean, never clickable.
    Unwatched,
    /// The subscription failed to start or ended mid-stream (it retries on
    /// the sync cadence while the panel stays visible).
    WatchFailed,
    /// A resolved frame with no patch and no files.
    Clean,
    Dirty {
        files: usize,
        additions: u32,
        deletions: u32,
        truncated: bool,
    },
}

/// The chat's space-row `git_detected` — `None` while the row itself has
/// not arrived from the watch (a git chat must not read as non-Git then).
fn chat_space_git(chat: &Chat, state: &crate::state::AppState) -> Option<bool> {
    chat.space_id
        .as_deref()
        .and_then(|space_id| state.space_row(space_id))
        .map(|space| space.git_detected)
}

/// The name the Changes row leads with: the project's, spelled exactly as
/// the sidebar spells it ([`holt_proto::Space::display_name`]) — `None`
/// only while the space row itself has not arrived.
fn chat_space_name(chat: &Chat, state: &crate::state::AppState) -> Option<String> {
    chat.space_id
        .as_deref()
        .and_then(|space_id| state.space_row(space_id))
        .map(|space| space.display_name().to_string())
}

/// The summary state for one render: pure, so the boundaries stay
/// unit-testable. `space_git` is `Some(false)` for a non-Git space row,
/// `None` while the row itself is still loading.
fn changes_summary(
    space_git: Option<bool>,
    snapshot_seen: bool,
    watch_failed: Option<&str>,
    resolved: Option<&CheckoutDiff>,
) -> ChangesSummary {
    match space_git {
        Some(false) => ChangesSummary::NotGit,
        _ if watch_failed.is_some() => ChangesSummary::WatchFailed,
        None => ChangesSummary::Loading,
        Some(true) => match resolved {
            None if !snapshot_seen => ChangesSummary::Loading,
            None => ChangesSummary::Unwatched,
            // Same clean judgment as the pane's diff_phase: an empty patch
            // AND no files.
            Some(diff) if diff.patch.trim().is_empty() && diff.files.is_empty() => {
                ChangesSummary::Clean
            }
            Some(diff) => ChangesSummary::Dirty {
                files: diff.files.len(),
                additions: diff.additions,
                deletions: diff.deletions,
                truncated: diff.truncated,
            },
        },
    }
}

/// The branch line under the section title, independent of Clean/Dirty: the
/// live branch name; "Detached · short sha" when HEAD carries no branch; and
/// nothing for an unborn repo (both fields `None` — never a fabricated
/// branch). The short sha is the same 7-char convention as the commit tab
/// title. Pure.
fn changes_branch_label(diff: &CheckoutDiff) -> Option<Cow<'static, str>> {
    if let Some(branch) = diff.branch.as_deref() {
        return Some(Cow::Owned(branch.to_string()));
    }
    diff.head_sha.as_deref().map(|sha| {
        let short: String = sha.chars().take(7).collect();
        Cow::Owned(t!("chat_controls.changes_detached", sha = short).into_owned())
    })
}

/// The Changes row's text after the icon: the project's name, then `·` and
/// the branch. The name alone when HEAD names nothing (an unborn
/// repository), the branch alone before the name is in. Pure.
fn changes_identity_label(name: Option<&str>, branch: Option<&str>) -> Option<SharedString> {
    match (name, branch) {
        (Some(name), Some(branch)) => Some(format!("{name} · {branch}").into()),
        (Some(name), None) => Some(name.to_string().into()),
        (None, branch) => branch.map(SharedString::from),
    }
}

/// The Changes row's shape: the one every state of the summary renders in,
/// so a status giving way to the entry moves nothing but the content. An
/// 18px line box with 5px above and below is a 28px row; a status long
/// enough to wrap grows the row instead of clipping. At rest it has no
/// plate — the entry's active and hover states bring that.
fn changes_row() -> gpui::Div {
    div()
        .w_full()
        .min_h(px(CHANGES_ROW_HEIGHT))
        .flex()
        .flex_row()
        .items_center()
        .px(px(CHANGES_ROW_PADDING))
        .py(px((CHANGES_ROW_HEIGHT - CHANGES_ROW_LINE_HEIGHT) / 2.0))
        .rounded(px(Theme::CONTROL_RADIUS))
        .line_height(px(CHANGES_ROW_LINE_HEIGHT))
}

/// The Changes row's line totals — `+22,000` and `-10,767` — grouped by
/// thousands: a number a person reads in full. Pure.
fn changes_stat_text(additions: u32, deletions: u32) -> (String, String) {
    (
        format!("+{}", crate::token_display::thousands(u64::from(additions))),
        format!("-{}", crate::token_display::thousands(u64::from(deletions))),
    )
}

/// The name a background row shows. An older engine's frame omits `name`;
/// the command stands in.
fn background_task_name(status: &BackgroundProcessStatus) -> String {
    status
        .name
        .clone()
        .unwrap_or_else(|| status.command.clone())
}

/// Color of an exited row's static dot. A zero exit is quiet; anything else
/// is the failure color. Pure, so the branch stays unit-testable.
fn exited_dot_color(status: &BackgroundProcessStatus, theme: &Theme) -> gpui::Hsla {
    if status.exit_code.unwrap_or(-1) == 0 {
        theme.text_faint
    } else {
        theme.danger
    }
}

/// A workflow row's progress (`N agents · tokens`, or agents only when no
/// tokens have been spent). Process rows have none. Pure.
fn background_meta(status: &BackgroundProcessStatus) -> Option<SharedString> {
    if status.kind != BackgroundProcessKind::Workflow {
        return None;
    }
    let agents = status.agents.unwrap_or(0);
    let label = match status.tokens.filter(|tokens| *tokens > 0) {
        Some(tokens) => t!(
            "shell_chrome.titlebar.background_workflow",
            agents = agents,
            tokens = crate::token_display::compact_tokens(tokens)
        )
        .to_string(),
        None => t!(
            "shell_chrome.titlebar.background_workflow_agents",
            count = agents
        )
        .to_string(),
    };
    Some(SharedString::from(label))
}

/// The Background section's armed workflow stop (issue #77): which run's
/// row took the first click, and when. A row is armed only while the WHOLE
/// identity matches — the chat (the engine indexes runs by chat and call
/// id, so call ids collide across chats), the call id, and the run's own
/// start: a replacement run that reuses the call id inside the arm window
/// is a different row, and one press on it must arm, never confirm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkflowStopArm {
    chat_id: String,
    call_id: String,
    started_at: u64,
    at: std::time::Instant,
}

impl WorkflowStopArm {
    /// Whether `status`'s row is the armed one, `window` being how long
    /// the arm waits for the confirming click.
    fn armed_for(&self, status: &BackgroundProcessStatus, window: Duration) -> bool {
        self.chat_id == status.chat_id
            && self.call_id == status.process_id
            && self.started_at == status.started_at
            && self.at.elapsed() <= window
    }
}

/// The Goal section's armed Resume (v0.11.0 feedback): Resume takes the
/// very slot Pause held, so a click landing as the status flipped used to
/// resume at once — and a resumed goal starts its round from whatever
/// Todo stands. The first click arms; only a second inside the window
/// resumes. Keyed like the `SetGoalPaused` call it guards — the chat and
/// the `expectedGeneration` — so a chat switch or a new generation (a
/// resume always opens one) never inherits it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GoalResumeArm {
    chat_id: String,
    generation: Option<String>,
    at: std::time::Instant,
}

impl GoalResumeArm {
    /// Whether this arm still confirms a Resume of `generation` in `chat_id`,
    /// `window` being how long it waits for the confirming click.
    fn armed_for(&self, chat_id: &str, generation: Option<&str>, window: Duration) -> bool {
        self.chat_id == chat_id
            && self.generation.as_deref() == generation
            && self.at.elapsed() <= window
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
        // A chat switch must not leave the Goal Resume arm able to confirm on
        // a return to its chat: the Goal section only renders under a goal,
        // so the check lives here, where every frame passes. Written during
        // render WITHOUT `cx.notify()` — the frame being built already
        // reflects it, and the arm's timer still runs.
        let selected = self.state.read(cx).selected_chat.clone();
        if self
            .goal_resume_arm
            .as_ref()
            .is_some_and(|arm| Some(arm.chat_id.as_str()) != selected.as_deref())
        {
            self.goal_resume_arm = None;
        }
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

    fn chat_controls_mode_section(
        &mut self,
        mode: ModeControl,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let method = mode.method;
        let tooltip: SharedString = mode.tooltip.into();
        div()
            .debug_selector(|| "chat-controls-mode-section".into())
            .flex_none()
            .w_full()
            .px(px(12.0))
            .py(px(10.0))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        crate::icons::icon(mode.icon)
                            .size(px(14.0))
                            .text_color(theme.text_muted),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .text_size(crate::typography::ui_rems(13.5))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .child(mode.name),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(crate::typography::ui_rems(11.5))
                            .text_color(theme.text_faint)
                            .child(mode.status),
                    )
                    .child(
                        div()
                            .id("chat-controls-mode-exit")
                            .debug_selector(|| "chat-controls-mode-exit".into())
                            .flex_none()
                            .size(px(24.0))
                            .rounded(px(6.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(|el| el.bg(crate::theme::ink(0.06)))
                            .tooltip(move |_, cx| {
                                cx.new(|_| crate::popover::TextTooltip(tooltip.clone()))
                                    .into()
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.exit_mode_from_chat_controls(method, cx);
                            }))
                            .child(
                                crate::icons::icon(crate::icons::CLOSE_CIRCLE)
                                    .size(px(13.0))
                                    .text_color(theme.text_muted),
                            ),
                    ),
            )
            .child(
                div()
                    .min_w_0()
                    .pl(px(20.0))
                    .line_clamp(4)
                    .text_size(crate::typography::ui_rems(12.0))
                    .line_height(px(17.0))
                    .text_color(theme.text_faint)
                    .child(mode.blurb),
            )
            .into_any_element()
    }

    fn chat_controls_goal_section(
        &mut self,
        goal: &ChatGoalState,
        phase: Option<LoopPhase>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let status_tint = goal_status_tint(phase, theme);
        let stopped = goal.status != GoalStatus::Active;
        let blocked = goal.status == GoalStatus::Blocked;
        let winding_down = matches!(phase, Some(LoopPhase::Stopping));
        let pause_available = if stopped {
            matches!(phase, Some(LoopPhase::Paused | LoopPhase::Blocked))
        } else {
            !winding_down
        };
        let target = crate::goal::GoalTarget::selected(self.state.read(cx));
        let window = Duration::from_millis(Self::GOAL_RESUME_ARM_MS);
        let resume_armed = stopped
            && pause_available
            && target.as_ref().is_some_and(|target| {
                self.goal_resume_arm.as_ref().is_some_and(|arm| {
                    arm.armed_for(&target.chat_id, target.generation.as_deref(), window)
                })
            });
        let pause_tooltip = if stopped {
            t!(if resume_armed {
                "sidebar_spaces.state_card.resume_confirm_tooltip"
            } else {
                "sidebar_spaces.state_card.resume_tooltip"
            })
        } else {
            t!("sidebar_spaces.state_card.pause_tooltip")
        };
        let mut section = div()
            .debug_selector(|| "chat-controls-goal-section".into())
            .flex_none()
            .w_full()
            .px(px(12.0))
            .py(px(10.0))
            .flex()
            .flex_col()
            .gap(px(5.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        crate::icons::icon(crate::icons::TARGET)
                            .size(px(14.0))
                            .flex_none()
                            .text_color(status_tint),
                    )
                    .child(
                        div()
                            .debug_selector(|| "chat-controls-goal-name".into())
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(crate::typography::ui_rems(13.5))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .child(goal_title(goal)),
                    )
                    .child(
                        div()
                            .id("chat-controls-goal-pause")
                            .debug_selector(|| "chat-controls-goal-pause".into())
                            .flex_none()
                            .size(px(24.0))
                            .rounded(px(6.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .when(pause_available, |el| {
                                el.cursor_pointer()
                                    .hover(|el| el.bg(crate::theme::ink(0.06)))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let Some(target) = target.as_ref() else {
                                            return;
                                        };
                                        if !stopped {
                                            this.set_goal_paused_from_controls(true, cx);
                                        } else if this.goal_resume_arm.as_ref().is_some_and(|arm| {
                                            arm.armed_for(
                                                &target.chat_id,
                                                target.generation.as_deref(),
                                                window,
                                            )
                                        }) {
                                            this.goal_resume_arm = None;
                                            this.set_goal_paused_from_controls(false, cx);
                                        } else {
                                            this.arm_goal_resume(target.clone(), cx);
                                        }
                                    }))
                            })
                            .when(!pause_available, |el| el.opacity(0.45))
                            .when(resume_armed, |el| el.bg(theme.accent.opacity(0.12)))
                            .tooltip(move |_, cx| {
                                cx.new(|_| {
                                    crate::popover::TextTooltip(pause_tooltip.clone().into())
                                })
                                .into()
                            })
                            .child(
                                crate::icons::icon(if stopped {
                                    crate::icons::PLAY
                                } else {
                                    crate::icons::PAUSE
                                })
                                .size(px(13.0))
                                .text_color(if resume_armed {
                                    theme.accent
                                } else {
                                    theme.text_muted
                                }),
                            ),
                    )
                    .child(
                        div()
                            .id("chat-controls-goal-stop")
                            .debug_selector(|| "chat-controls-goal-stop".into())
                            .flex_none()
                            .size(px(24.0))
                            .rounded(px(6.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(|el| el.bg(crate::theme::ink(0.06)))
                            .tooltip(|_, cx| {
                                cx.new(|_| {
                                    crate::popover::TextTooltip(
                                        t!("sidebar_spaces.state_card.clear_tooltip").into(),
                                    )
                                })
                                .into()
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.clear_goal_from_controls(window, cx);
                            }))
                            .child(
                                crate::icons::icon(crate::icons::CLOSE_CIRCLE)
                                    .size(px(13.0))
                                    .text_color(theme.text_muted),
                            ),
                    ),
            )
            .child(
                div()
                    .pl(px(20.0))
                    .child(goal_status(goal, phase, theme, cx)),
            )
            .child(
                div()
                    .debug_selector(|| "chat-controls-goal-objective".into())
                    .min_w_0()
                    .pl(px(20.0))
                    .line_clamp(5)
                    .text_size(crate::typography::ui_rems(12.0))
                    .line_height(px(17.0))
                    .text_color(theme.text_muted)
                    .child(SharedString::from(goal.text.clone())),
            );
        if !goal.steps.is_empty() {
            let verified = goal.steps.iter().filter(|step| step.done).count();
            let total = goal.steps.len();
            section = section.child(
                div()
                    .id("chat-controls-goal-verified")
                    .debug_selector(|| "chat-controls-goal-verified".into())
                    .pl(px(20.0))
                    .mt(px(2.0))
                    .text_size(crate::typography::ui_rems(11.5))
                    .text_color(theme.text_faint)
                    .child(t!(
                        "sidebar_spaces.state_card.verified_count",
                        verified = verified,
                        total = total
                    ))
                    .tooltip(move |_, cx| {
                        cx.new(|_| {
                            crate::popover::TextTooltip(
                                t!(
                                    "sidebar_spaces.state_card.verified_tooltip",
                                    verified = verified,
                                    total = total
                                )
                                .into(),
                            )
                        })
                        .into()
                    }),
            );
        }
        if let Some(reason) = goal_reason_line(goal) {
            section = section.child(
                div()
                    .debug_selector(|| "chat-controls-goal-reason".into())
                    .pl(px(20.0))
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap(px(5.0))
                    .text_size(crate::typography::ui_rems(12.0))
                    .line_height(px(17.0))
                    .text_color(if blocked {
                        status_tint
                    } else {
                        theme.text_faint
                    })
                    .when(blocked, |el| {
                        el.child(
                            crate::icons::icon(crate::icons::DANGER_TRIANGLE)
                                .size(px(12.0))
                                .flex_none()
                                .mt(px(2.0)),
                        )
                    })
                    .child(div().min_w_0().line_clamp(4).child(reason)),
            );
        }
        section.into_any_element()
    }

    fn chat_controls_todo_section(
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

    /// The read-only Changes section: the selected chat's live
    /// branch and working-tree line totals, read straight off the frames the
    /// summary's own `WatchCheckoutDiffs` subscription folds — the patch
    /// text is never parsed (it runs to megabytes; the counts are fields).
    /// A title, then one row: the branch icon, `project · branch`, and the
    /// totals at the right end. Strictly read-only: no branch switching or staging —
    /// the Composer picker owns those. The only affordance is the Clean/Dirty
    /// row itself, which aims the panel's canonical working-tree diff tab;
    /// its plate is that row's active state — the pane showing that tab —
    /// and its hover, never its resting look. The other states render a
    /// named status in the same row shape and no entry at all, so no click
    /// can create a forever-Preparing diff and Loading → Dirty moves nothing
    /// but the content.
    fn chat_controls_changes_section(
        &mut self,
        chat: &Chat,
        space_git: Option<bool>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let resolved = resolve_diff(&self.chat_controls_changes, chat);
        let summary = changes_summary(
            space_git,
            self.chat_controls_snapshot_seen,
            self.chat_controls_watch_failed.as_deref(),
            resolved,
        );
        let branch = resolved
            .and_then(changes_branch_label)
            .map(SharedString::from);
        let name = {
            let state = self.state.read(cx);
            chat_space_name(chat, state)
        };
        let label = changes_identity_label(name.as_deref(), branch.as_deref());
        // A clean tree keeps both totals, at zero: the row holds its shape
        // and the eye its landmarks.
        let stats = match summary {
            ChangesSummary::Clean => Some((0, 0, false)),
            ChangesSummary::Dirty {
                additions,
                deletions,
                truncated,
                ..
            } => Some((additions, deletions, truncated)),
            _ => None,
        };
        let watch_error = self.chat_controls_watch_failed.clone();
        let mut section = div()
            .debug_selector(|| "chat-controls-changes-section".into())
            .w_full()
            .px(px(CHANGES_SECTION_PADDING))
            .pt(px(11.0))
            .pb(px(8.0))
            .flex()
            .flex_col()
            .gap(px(7.0))
            .child(
                // The branch icon lives in the row, so the title stands
                // alone, a label rather than a headline.
                div()
                    .pl(px(CHANGES_TITLE_INDENT))
                    .text_size(crate::typography::ui_rems(13.0))
                    .text_color(theme.text_muted)
                    .child(t!("chat_controls.changes")),
            );
        match summary {
            // The two states that may open the working-tree diff. The whole
            // row is the entry: clean opens the existing (empty) diff too.
            ChangesSummary::Clean | ChangesSummary::Dirty { .. } => {
                let tooltip: SharedString = t!("changes_git.scope.working_tree").into();
                let mut identity = div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(14.0))
                    .child(
                        crate::icons::icon(crate::icons::GIT_BRANCH)
                            .size(px(15.0))
                            .flex_none()
                            .text_color(theme.text),
                    );
                // An unborn repo (no branch, no HEAD sha) still names its
                // project rather than a fabricated branch. A long label
                // truncates — it never widens the panel.
                if let Some(label) = label {
                    identity = identity.child(
                        div()
                            .debug_selector(|| "chat-controls-changes-branch".into())
                            .min_w_0()
                            .truncate()
                            .text_size(crate::typography::ui_rems(13.0))
                            .text_color(theme.text)
                            .child(label),
                    );
                }
                let active = self.chat_controls_changes_active(cx);
                let mut row = changes_row()
                    .id("chat-controls-changes-open")
                    .debug_selector(|| "chat-controls-changes-open".into())
                    .gap(px(8.0))
                    .cursor_pointer()
                    .when(active, |el| el.bg(crate::theme::ink(0.06)))
                    .hover(move |el| el.bg(crate::theme::ink(if active { 0.10 } else { 0.06 })))
                    .tooltip(move |_, cx| {
                        cx.new(|_| crate::popover::TextTooltip(tooltip.clone()))
                            .into()
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_chat_controls_changes(cx);
                    }))
                    .child(identity);
                if let Some((additions, deletions, truncated)) = stats {
                    let (added, removed) = changes_stat_text(additions, deletions);
                    // A zero total is the quiet tint whatever the others say.
                    let tint = |value: u32, colour: gpui::Hsla| {
                        if value == 0 { theme.text_faint } else { colour }
                    };
                    let counts = div()
                        .debug_selector(|| "chat-controls-changes-stats".into())
                        .flex_none()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .text_size(crate::typography::ui_rems(13.0))
                        .child(
                            div()
                                .debug_selector(|| "chat-controls-changes-additions".into())
                                .flex_none()
                                .text_color(tint(additions, theme.diff_add))
                                .child(SharedString::from(added)),
                        )
                        .child(
                            div()
                                .debug_selector(|| "chat-controls-changes-deletions".into())
                                .flex_none()
                                .text_color(tint(deletions, theme.diff_del))
                                .child(SharedString::from(removed)),
                        );
                    row = row.child(counts);
                    if truncated {
                        row = row.child(
                            div()
                                .debug_selector(|| "chat-controls-changes-truncated".into())
                                .flex_none()
                                .text_size(crate::typography::ui_rems(10.0))
                                .px(px(6.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(theme.warning.opacity(0.08))
                                .text_color(theme.warning.opacity(0.75))
                                .child(t!("chat_controls.changes_truncated")),
                        );
                    }
                }
                section = section.child(row);
            }
            // Every other state is a named status with NO clickable entry:
            // a non-Git folder, an inaccessible one, a pending
            // snapshot, and a failed subscription are all distinct from a
            // clean tree.
            ChangesSummary::NotGit | ChangesSummary::Loading | ChangesSummary::Unwatched => {
                let label = match summary {
                    ChangesSummary::NotGit => t!("chat_controls.changes_not_git"),
                    ChangesSummary::Loading => t!("chat_controls.changes_loading"),
                    _ => t!("chat_controls.changes_unavailable"),
                };
                section = section.child(
                    changes_row()
                        .debug_selector(|| "chat-controls-changes-status".into())
                        .text_size(crate::typography::ui_rems(12.0))
                        .text_color(theme.text_faint)
                        .child(label),
                );
            }
            ChangesSummary::WatchFailed => {
                let error = watch_error.unwrap_or_default();
                section = section.child(
                    changes_row()
                        .debug_selector(|| "chat-controls-changes-status".into())
                        .min_w_0()
                        .line_clamp(3)
                        .text_size(crate::typography::ui_rems(12.0))
                        .text_color(theme.text_faint)
                        .child(t!("chat_controls.changes_watch_failed", error = error)),
                );
            }
        }
        section.into_any_element()
    }

    /// How long an armed Background workflow-stop waits for the confirming
    /// click — the same window the transcript row's arm uses.
    const WORKFLOW_STOP_ARM_MS: u64 = 2500;

    /// How long an armed Goal Resume waits for the confirming click — the
    /// same window as the other arms.
    const GOAL_RESUME_ARM_MS: u64 = 2500;

    /// The Background section: the selected chat's processes and live
    /// workflow runs, one single line each, read straight off the standing
    /// `WatchBackgroundProcesses` frames
    /// [`crate::state::AppState::apply_background_processes`] folds. That watch is attach-scoped
    /// — it runs whether or not this panel is open, so closing the panel
    /// never stops, removes, or hides background work — and it is also what
    /// removes an exited row
    /// ([`crate::state::AppState::remove_exited_background_processes`]); this
    /// section issues no request of its own. No rows, no section at all.
    fn chat_controls_background_section(
        &mut self,
        body_max_height: f32,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        // A chat switch must not leave an older chat's arm able to act on the
        // new context's same-named run: the Transcript clears its own arm on
        // a switch and this field mirrors that. Written during render
        // WITHOUT `cx.notify()` — the frame being built already reflects it,
        // and a notify from render would loop; the arm's timer still runs,
        // so the state settles either way.
        let selected = self.state.read(cx).selected_chat.clone();
        if self
            .workflow_stop_arm
            .as_ref()
            .is_some_and(|arm| Some(arm.chat_id.as_str()) != selected.as_deref())
        {
            self.workflow_stop_arm = None;
        }
        let statuses = self.background_processes(cx);
        if statuses.is_empty() {
            return None;
        }
        let engine = self.state.read(cx).engine().cloned();
        let header = div()
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .child(
                crate::icons::icon(crate::icons::BACKGROUND_TASKS)
                    .size(px(14.0))
                    .flex_none()
                    .text_color(theme.text_muted),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(crate::typography::ui_rems(13.0))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme.text)
                    .child(t!("chat_controls.background")),
            );
        let rows = statuses
            .iter()
            .map(|status| self.chat_controls_background_row(status, engine.clone(), theme, cx))
            .collect::<Vec<_>>();
        let floor_rows = if body_max_height >= MIN_BODY_FOR_LIST_FLOOR {
            statuses.len().min(SCROLL_LIST_FLOOR_ROWS)
        } else {
            0
        };
        let min_h =
            floor_rows as f32 * BG_ROW_HEIGHT + (floor_rows.saturating_sub(1) as f32) * BG_ROW_GAP;
        let bg_scroll = self.chat_controls_bg_scroll.clone();
        Some(
            div()
                .debug_selector(|| "chat-controls-background-section".into())
                .w_full()
                .flex_initial()
                .min_h_0()
                .px(px(12.0))
                .py(px(10.0))
                .flex()
                .flex_col()
                .gap(px(BG_ROW_GAP))
                .child(header)
                .child(
                    scrollable_section_list("chat-controls-bg-list", min_h, &bg_scroll)
                        .gap(px(BG_ROW_GAP))
                        .children(rows),
                )
                .into_any_element(),
        )
    }

    /// This chat's background rows — processes and live workflow runs alike
    /// — filtered from the standing watch frames by the selected chat. The
    /// engine merges the two lists and orders them (`started_at` then id);
    /// the frame order is the render order.
    fn background_processes(&self, cx: &App) -> Vec<BackgroundProcessStatus> {
        let Some(chat) = self.state.read(cx).selected_chat.clone() else {
            return Vec::new();
        };
        self.state
            .read(cx)
            .background_processes
            .iter()
            .filter(|status| status.chat_id == chat)
            .cloned()
            .collect()
    }

    /// Arm the Background section's workflow stop (issue #77): the row's
    /// button turns danger-dressed until the confirming click or this
    /// timer's lapse. The arm is keyed by the whole run identity — see
    /// [`WorkflowStopArm`].
    fn arm_workflow_stop(&mut self, status: &BackgroundProcessStatus, cx: &mut Context<Self>) {
        let arm = WorkflowStopArm {
            chat_id: status.chat_id.clone(),
            call_id: status.process_id.clone(),
            started_at: status.started_at,
            at: std::time::Instant::now(),
        };
        self.workflow_stop_arm = Some(arm.clone());
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(Self::WORKFLOW_STOP_ARM_MS))
                .await;
            this.update(cx, |this, cx| {
                // Generation guard: the timer only retires its own arm.
                if this.workflow_stop_arm.as_ref() == Some(&arm) {
                    this.workflow_stop_arm = None;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Arm the Goal section's Resume: the slot's button stays accent-dressed
    /// until the confirming click or this timer's lapse — see
    /// [`GoalResumeArm`].
    fn arm_goal_resume(&mut self, target: crate::goal::GoalTarget, cx: &mut Context<Self>) {
        let arm = GoalResumeArm {
            chat_id: target.chat_id,
            generation: target.generation,
            at: std::time::Instant::now(),
        };
        self.goal_resume_arm = Some(arm.clone());
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(Self::GOAL_RESUME_ARM_MS))
                .await;
            this.update(cx, |this, cx| {
                // Generation guard: the timer only retires its own arm.
                if this.goal_resume_arm.as_ref() == Some(&arm) {
                    this.goal_resume_arm = None;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Fire one process control call — `KillBackgroundProcess` (a running
    /// row's Stop) or `RemoveBackgroundProcess` (an exited row's ×: the
    /// hand retry of the remove its exit frame already sent).
    /// Failure stays a `tracing::warn!`: the row keeps whatever state the
    /// next watch frame reports and the button remains for a retry — no
    /// local fake success, and a kill never removes its row.
    fn send_background_process_action(
        engine: crate::state::EngineHandle,
        method: &'static str,
        process_id: String,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |_, _| {
            if let Err(error) = engine
                .client()
                .call(method, serde_json::json!({ "processId": process_id }))
                .await
            {
                tracing::warn!(%error, "background process action failed");
            }
        })
        .detach();
    }

    /// One line: a status mark, the task name, a workflow's progress, and
    /// stop/remove at the right end. A workflow's stop is the armed
    /// two-click kind ending in `StopWorkflow`, never a kill; a running
    /// process offers only Stop (a kill keeps the row listed); an exited
    /// process only Remove — the retry of the remove its exit frame already
    /// sent, kept for a refused one. A process row opens its log; a workflow
    /// row does not. The stop/remove button does not.
    fn chat_controls_background_row(
        &mut self,
        status: &BackgroundProcessStatus,
        engine: Option<crate::state::EngineHandle>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = status.process_id.clone();
        let is_workflow = status.kind == BackgroundProcessKind::Workflow;
        // Stop (running) or remove (exited) at the right end. A workflow's
        // stop is the two-step kind — it withdraws agents irreversibly.
        let act = if let Some(engine) = engine {
            let is_running = status.running;
            let armed = is_workflow
                && self.workflow_stop_arm.as_ref().is_some_and(|arm| {
                    arm.armed_for(status, Duration::from_millis(Self::WORKFLOW_STOP_ARM_MS))
                });
            let stop_hint: SharedString = t!(if armed {
                "shell_chrome.titlebar.background_stop_confirm"
            } else if is_workflow {
                "shell_chrome.titlebar.background_stop_workflow"
            } else {
                "shell_chrome.titlebar.background_stop"
            })
            .into();
            let clear_hint: SharedString = t!("shell_chrome.titlebar.background_clear").into();
            let hint = if is_workflow || is_running {
                stop_hint
            } else {
                clear_hint
            };
            let icon_color = if armed {
                theme.danger
            } else {
                theme.text_muted
            };
            let chat_id = status.chat_id.clone();
            let click_id = id.clone();
            let pressed = status.clone();
            let act_id = format!("chat-controls-bg-act-{id}");
            let act = div()
                .id(SharedString::from(act_id.clone()))
                .debug_selector(move || act_id.clone())
                .size(px(24.0))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(Theme::CONTROL_RADIUS))
                .cursor_pointer()
                .when(armed, |el| el.bg(theme.danger.opacity(0.12)))
                .tooltip(move |_, cx| cx.new(|_| crate::popover::TextTooltip(hint.clone())).into())
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    if armed {
                        // The confirming click: retire the arm and route the
                        // stop through `Shell::stop_workflow` — the same RPC
                        // and failure notice as the transcript row's. Never a
                        // kill (ADR-workflow-runs-ride-the-background-list).
                        this.workflow_stop_arm = None;
                        cx.notify();
                        this.stop_workflow(chat_id.clone(), click_id.clone(), cx);
                    } else if is_workflow {
                        this.arm_workflow_stop(&pressed, cx);
                    } else {
                        let (method, process_id) = if is_running {
                            (methods::KILL_BACKGROUND_PROCESS, click_id.clone())
                        } else {
                            (methods::REMOVE_BACKGROUND_PROCESS, click_id.clone())
                        };
                        Self::send_background_process_action(
                            engine.clone(),
                            method,
                            process_id,
                            cx,
                        );
                    }
                }))
                .child(
                    crate::icons::icon(if is_workflow || is_running {
                        crate::icons::STOP
                    } else {
                        crate::icons::CLOSE
                    })
                    .size_3()
                    .text_color(icon_color),
                );
            Some(act.into_any_element())
        } else {
            None
        };
        let state_id = format!("chat-controls-bg-state-{id}");
        let state_mark = if status.running {
            crate::loaders::busy_ring(state_id.clone(), 12.0, 1.5, theme.busy, cx.entity_id(), cx)
        } else {
            let dot = 12.0 - 2.0 * 1.5;
            let color = exited_dot_color(status, theme);
            let selector = format!("{state_id}-dot");
            div()
                .size(px(12.0))
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .debug_selector(move || selector)
                .child(div().size(px(dot)).rounded(px(dot / 2.0)).bg(color))
                .into_any_element()
        };
        let name_id = format!("chat-controls-bg-name-{id}");
        let command = status.command.clone();
        let row_id = format!("chat-controls-bg-row-{id}");
        let opens_log = status.kind == BackgroundProcessKind::Process;
        let open_status = status.clone();
        div()
            .id(SharedString::from(row_id.clone()))
            .debug_selector(move || row_id)
            .when(opens_log, |el| {
                el.cursor_pointer()
                    .hover(|style| style.bg(crate::theme::ink(0.04)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_process_log(&open_status, cx);
                    }))
            })
            .w_full()
            .h(px(BG_ROW_HEIGHT))
            .px(px(8.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .rounded(px(Theme::CONTROL_RADIUS))
            .child(
                div()
                    .debug_selector({
                        let state_id = state_id.clone();
                        move || state_id
                    })
                    .flex_none()
                    .child(state_mark),
            )
            .child(
                div()
                    .id(SharedString::from(name_id.clone()))
                    .debug_selector(move || name_id)
                    .min_w_0()
                    .flex_shrink(1.0)
                    .text_size(crate::typography::ui_rems(13.0))
                    .text_color(theme.text)
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .truncate()
                    .tooltip(move |_, cx| {
                        cx.new(|_| crate::popover::TextTooltip(command.clone().into()))
                            .into()
                    })
                    .child(background_task_name(status)),
            )
            .children(background_meta(status).map(|label| {
                div()
                    .flex_none()
                    .text_size(crate::typography::ui_rems(11.0))
                    .text_color(theme.text_faint)
                    .child(label)
            }))
            .child(div().flex_1().min_w_0())
            .children(act)
            .into_any_element()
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

    /// Arm the Changes summary's `WatchCheckoutDiffs` subscription
    /// (idempotent on the live task). Only the visible render path calls
    /// this, and only for a git-detected chat — the engine's shared watcher
    /// stops with its last subscriber, so a hidden panel runs no background
    /// capture. Failures retry on the flat 2 s cadence the Changes pane
    /// uses, flagging [`ChangesSummary::WatchFailed`] meanwhile. A Chat
    /// switch does NOT restart the subscription: frames are addressed by
    /// checkout id and re-resolved per selected chat.
    fn ensure_chat_controls_watch(&mut self, cx: &mut Context<Self>) {
        if self.chat_controls_watch.is_some() {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            // Engine still booting — retry on the next render.
            return;
        };
        self.chat_controls_watch = Some(cx.spawn(async move |this, cx| {
            loop {
                let detail: String = match engine
                    .client()
                    .subscribe(methods::WATCH_CHECKOUT_DIFFS, serde_json::json!({}))
                    .await
                {
                    Ok(mut rx) => {
                        // The stream's first frame is always the opening
                        // list snapshot: past it, a missing frame for this
                        // chat's checkout means Unwatched, not Loading.
                        let mut first_frame = true;
                        while let Some(value) = rx.recv().await {
                            let alive = this.update(cx, |this, cx| {
                                this.chat_controls_watch_failed = None;
                                // An opening list folds nothing when it is
                                // empty — and that is exactly the case that
                                // settles Loading into Unwatched — so the
                                // first frame always re-renders.
                                let opening = std::mem::take(&mut first_frame);
                                if opening {
                                    this.chat_controls_snapshot_seen = true;
                                }
                                let folded =
                                    apply_diff_frame(&mut this.chat_controls_changes, value);
                                if opening || folded {
                                    cx.notify();
                                }
                            });
                            if alive.is_err() {
                                return;
                            }
                        }
                        // Stream ended (engine restart / reconnect): the
                        // interrupted phrase names it in the banner.
                        t!("changes_git.watch.interrupted").into_owned()
                    }
                    Err(err) => err.to_string(),
                };
                let alive = this.update(cx, |this, cx| {
                    this.chat_controls_watch_failed = Some(detail);
                    cx.notify();
                });
                if alive.is_err() {
                    return;
                }
                cx.background_executor().timer(Duration::from_secs(2)).await;
            }
        }));
    }

    /// Whether the Changes row is active: the right pane is open and its
    /// showing surface is the canonical working-tree diff this row opens —
    /// the Titlebar trigger's rule one level down, following what is
    /// visible rather than the click that made it so. Closing the tab or
    /// walking to another surface clears it with no bookkeeping of its own.
    fn chat_controls_changes_active(&self, cx: &App) -> bool {
        self.right_pane_open(cx)
            && matches!(
                self.resolved_right_active(cx),
                RightSurface::Diff(id)
                    if self.worktree_diff_tabs.get(&self.panel_key(cx)) == Some(&id)
            )
    }

    /// Drop the summary subscription and its folded frames. Called on every
    /// early exit of the visible path (route, panel visibility, no chat,
    /// non-Git space). No `cx.notify()` here: the caller's render already
    /// drives this frame, and a notify from inside render would loop.
    fn stop_chat_controls_watch(&mut self) {
        if self.chat_controls_watch.take().is_none()
            && self.chat_controls_changes.is_empty()
            && !self.chat_controls_snapshot_seen
            && self.chat_controls_watch_failed.is_none()
        {
            return;
        }
        self.chat_controls_changes.clear();
        self.chat_controls_snapshot_seen = false;
        self.chat_controls_watch_failed = None;
    }

    fn exit_mode_from_chat_controls(&mut self, method: &'static str, cx: &mut Context<Self>) {
        let mode = if method == methods::EXIT_PLAN_MODE {
            t!("sidebar_spaces.state_card.plan_name")
        } else {
            t!("sidebar_spaces.state_card.provider_name")
        };
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.push_holt_notice(
                super::HoltNoticeKind::Error,
                t!(
                    "sidebar_spaces.state_card.mode_engine_unreachable",
                    mode = mode
                )
                .into(),
                cx,
            );
            return;
        };
        let Some(chat_id) = self.state.read(cx).selected_chat.clone() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            if let Err(error) = engine
                .client()
                .call(method, serde_json::json!({ "chatId": chat_id }))
                .await
            {
                tracing::warn!(error = %error, method, "leaving a mode from Chat Controls failed");
                let _ = this.update(cx, |this, cx| {
                    this.push_holt_notice(
                        super::HoltNoticeKind::Error,
                        t!(
                            "sidebar_spaces.state_card.mode_leave_failed",
                            mode = mode,
                            error = error
                        )
                        .into(),
                        cx,
                    );
                });
            }
        })
        .detach();
    }

    fn set_goal_paused_from_controls(&mut self, paused: bool, cx: &mut Context<Self>) {
        if !paused
            && !matches!(
                crate::goal::loop_phase(self.state.read(cx)),
                Some(LoopPhase::Paused | LoopPhase::Blocked)
            )
        {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.push_holt_notice(
                super::HoltNoticeKind::Error,
                t!("sidebar_spaces.state_card.goal_engine_unreachable").into(),
                cx,
            );
            return;
        };
        let Some(target) = crate::goal::GoalTarget::selected(self.state.read(cx)) else {
            return;
        };
        let request = if paused {
            None
        } else {
            self.state.read(cx).selected_chat_row().and_then(|chat| {
                crate::goal::run_request_for_chat(
                    chat,
                    self.composer.read(cx).pickers().read(cx),
                    cx,
                )
            })
        };
        cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(
                    methods::SET_GOAL_PAUSED,
                    serde_json::json!({
                        "chatId": target.chat_id,
                        "expectedGeneration": target.generation,
                        "paused": paused,
                        "request": request,
                    }),
                )
                .await;
            if let Err(error) = result {
                tracing::warn!(error = %error, "SetGoalPaused from Chat Controls failed");
                let _ = this.update(cx, |this, cx| {
                    let message = if paused {
                        t!("sidebar_spaces.state_card.pause_failed", error = error)
                    } else {
                        t!("sidebar_spaces.state_card.resume_failed", error = error)
                    };
                    this.push_holt_notice(super::HoltNoticeKind::Error, message.into(), cx);
                });
            }
        })
        .detach();
    }

    fn clear_goal_from_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.push_holt_notice(
                super::HoltNoticeKind::Error,
                t!("sidebar_spaces.state_card.goal_engine_unreachable").into(),
                cx,
            );
            return;
        };
        let Some(target) = crate::goal::GoalTarget::selected(self.state.read(cx)) else {
            return;
        };
        let confirmation = crate::goal::confirm_clear(window, cx);
        cx.spawn(async move |this, cx| {
            if !confirmation.await
                || !this
                    .update(cx, |this, cx| target.is_current(this.state.read(cx)))
                    .unwrap_or(false)
            {
                return;
            }
            let result = engine
                .client()
                .call(
                    methods::CLEAR_GOAL,
                    serde_json::json!({
                        "chatId": target.chat_id,
                        "expectedGeneration": target.generation,
                    }),
                )
                .await;
            match result {
                Ok(_) => {
                    let _ = this.update(cx, |this, cx| {
                        this.push_holt_notice(
                            super::HoltNoticeKind::Plain,
                            t!("sidebar_spaces.state_card.goal_cleared").into(),
                            cx,
                        );
                    });
                }
                Err(error) => {
                    tracing::warn!(error = %error, "ClearGoal from Chat Controls failed");
                    let _ = this.update(cx, |this, cx| {
                        this.push_holt_notice(
                            super::HoltNoticeKind::Error,
                            t!("sidebar_spaces.state_card.clear_failed", error = error).into(),
                            cx,
                        );
                    });
                }
            }
        })
        .detach();
    }
}

fn goal_title(goal: &ChatGoalState) -> SharedString {
    goal.name
        .clone()
        .unwrap_or_else(|| t!("sidebar_spaces.state_card.goal_fallback").into_owned())
        .into()
}

/// One compact phase/round label. A later round keeps its number in every
/// phase, while blocked additionally gets its own icon and tint.
fn goal_status_label(goal: &ChatGoalState, phase: LoopPhase) -> SharedString {
    let verb: Cow<'static, str> = match phase {
        LoopPhase::Starting => t!("sidebar_spaces.state_card.status_starting"),
        LoopPhase::Working => t!("sidebar_spaces.state_card.status_working"),
        LoopPhase::Checking => t!("sidebar_spaces.state_card.status_checking"),
        LoopPhase::Queued => t!("sidebar_spaces.state_card.status_queued"),
        LoopPhase::AwaitingAnswer => t!("sidebar_spaces.state_card.status_awaiting"),
        LoopPhase::Paused => t!("sidebar_spaces.state_card.status_paused"),
        LoopPhase::Blocked => t!("sidebar_spaces.state_card.status_blocked"),
        LoopPhase::Stopping => t!("sidebar_spaces.state_card.status_stopping"),
    };
    if goal.iteration == 0 || phase == LoopPhase::Starting {
        verb.into()
    } else {
        t!(
            "sidebar_spaces.state_card.status_round",
            n = goal.iteration,
            verb = verb
        )
        .into()
    }
}

fn goal_status(
    goal: &ChatGoalState,
    phase: Option<LoopPhase>,
    theme: &Theme,
    cx: &mut Context<Shell>,
) -> AnyElement {
    let live = matches!(
        phase,
        Some(LoopPhase::Starting | LoopPhase::Working | LoopPhase::Checking)
    );
    let opacity = if live {
        let beat = motion::pulse_delta(&motion::HOLT_PULSE, cx.entity_id(), cx);
        motion::lerp(0.5, 1.0, motion::pulse_wave(beat))
    } else {
        1.0
    };
    div()
        .flex_none()
        .text_size(crate::typography::ui_rems(11.5))
        .line_height(px(17.0))
        .text_color(goal_status_tint(phase, theme))
        .opacity(opacity)
        .child(phase.map_or_else(
            || t!("sidebar_spaces.state_card.status_unavailable").into(),
            |phase| goal_status_label(goal, phase),
        ))
        .into_any_element()
}

fn goal_status_tint(phase: Option<LoopPhase>, theme: &Theme) -> gpui::Hsla {
    match phase {
        Some(LoopPhase::Blocked) => crate::theme::AccentColor::Orange.primary(theme.appearance),
        Some(LoopPhase::AwaitingAnswer) => theme.accent,
        Some(LoopPhase::Paused) => theme.text_muted,
        _ => theme.text_faint,
    }
}

fn goal_reason_line(goal: &ChatGoalState) -> Option<String> {
    if goal.eval_failures > 0 {
        return Some(
            t!(
                "sidebar_spaces.state_card.verifier_failed",
                count = goal.eval_failures
            )
            .into(),
        );
    }
    goal.last_reason.clone()
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use gpui::{Render, Subscription, size};
    use holt_doc::{
        MessagePart, MessageRole, MessageStatus, SessionMessageEntry, TodoCardItem, TodoItemStatus,
    };
    use holt_proto::{ChatPlanState, PermissionMode};

    use super::*;
    use crate::state::AppState;

    struct ControlsView {
        shell: gpui::Entity<Shell>,
        _observe: Subscription,
    }

    impl Render for ControlsView {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let theme = Theme::of(cx).clone();
            let viewport = window.viewport_size();
            let (titlebar, controls) = self.shell.update(cx, |shell, cx| {
                shell.viewport_width = f32::from(viewport.width);
                let on_canvas = shell.session_title_bits(cx).3;
                let titlebar = matches!(shell.route, Route::Chat)
                    .then(|| shell.render_session_title_trailing(on_canvas, &theme, cx));
                let controls = shell.render_chat_controls(&theme, viewport, cx);
                (titlebar, controls)
            });
            div()
                .size_full()
                .flex()
                .flex_col()
                .child(
                    div()
                        .h(px(Theme::TITLEBAR_HEIGHT))
                        .w_full()
                        .children(titlebar),
                )
                .child(div().flex_1().children(controls))
        }
    }

    #[derive(Default)]
    struct RecordingEngine {
        calls: Mutex<Vec<(String, serde_json::Value)>>,
    }

    #[async_trait::async_trait]
    impl holt_rpc::RpcService for RecordingEngine {
        async fn handle(
            &self,
            method: &str,
            params: serde_json::Value,
        ) -> Result<holt_rpc::RpcReply, holt_rpc::RpcError> {
            if [
                methods::SET_GOAL_PAUSED,
                methods::CLEAR_GOAL,
                methods::EXIT_PLAN_MODE,
                methods::EXIT_PROVIDER_MODE,
            ]
            .contains(&method)
            {
                self.calls
                    .lock()
                    .expect("recorded RPC lock")
                    .push((method.to_string(), params));
                return holt_rpc::RpcReply::value(&serde_json::json!({}));
            }
            Err(holt_rpc::RpcError::UnknownMethod(method.to_string()))
        }
    }

    fn plain_chat(id: &str) -> Chat {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "deviceId": "test-device",
            "archived": false,
            "cwd": "/tmp",
            "createdAt": "2026-10-10T00:00:00Z"
        }))
        .expect("valid Chat fixture")
    }

    fn goal(status: GoalStatus, generation: &str) -> ChatGoalState {
        ChatGoalState {
            text: "ship the compaction slice and prove it holds".into(),
            generation: Some(generation.into()),
            name: Some("Ship compaction".into()),
            steps: vec![
                holt_proto::GoalStep {
                    text: "Freeze the change set".into(),
                    done: true,
                },
                holt_proto::GoalStep {
                    text: "Wire the verifier".into(),
                    done: false,
                },
            ],
            status,
            iteration: 3,
            no_progress: 0,
            eval_failures: 0,
            started_at: chrono::Utc::now(),
            last_reason: Some("The regression check is still missing".into()),
            objective_stated_at: None,
        }
    }

    fn user_entry(id: &str) -> SessionMessageEntry {
        SessionMessageEntry {
            id: id.into(),
            role: MessageRole::User,
            parts: vec![MessagePart::Text {
                id: "t0".into(),
                text: "track this work".into(),
            }],
            created_at: 0,
            device_id: "dev".into(),
            status: None,
            continuation_of: None,
        }
    }

    fn todo_transcript(items: Vec<TodoCardItem>) -> Vec<SessionMessageEntry> {
        vec![
            user_entry("u1"),
            SessionMessageEntry {
                id: "r1".into(),
                role: MessageRole::Assistant,
                parts: vec![MessagePart::TodoCard {
                    id: "todo-card".into(),
                    items,
                }],
                created_at: 1,
                device_id: "dev".into(),
                status: Some(MessageStatus::Streaming),
                continuation_of: None,
            },
        ]
    }

    fn long_todos() -> Vec<TodoCardItem> {
        (0..12)
            .map(|index| TodoCardItem {
                title: format!("task {index}"),
                status: match index {
                    0 => TodoItemStatus::Done,
                    1 => TodoItemStatus::Cancelled,
                    2 => TodoItemStatus::Unknown,
                    9 => TodoItemStatus::InProgress,
                    _ => TodoItemStatus::Pending,
                },
            })
            .collect()
    }

    fn make_shell(
        cx: &mut gpui::TestAppContext,
        chats: Vec<Chat>,
        transcript: Vec<SessionMessageEntry>,
        expanded: bool,
    ) -> (gpui::Entity<Shell>, gpui::Entity<AppState>) {
        cx.update(|cx| cx.set_global(Theme::dark()));
        let state = cx.new(|_| {
            let mut state = AppState::new();
            state.selected_chat = chats.first().map(|chat| chat.id.clone());
            state.chats = chats;
            state.transcript = transcript;
            state
        });
        let shell = cx.new(|cx| {
            let mut shell = Shell::new(
                state.clone(),
                crate::state::EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            );
            shell.route = Route::Chat;
            // Chat Controls are offered only with the sidebar collapsed.
            shell.settings.sidebar_collapsed = true;
            shell.settings.state_card_expanded = expanded;
            shell
        });
        (shell, state)
    }

    fn set_phase(state: &mut AppState, generation: &str, phase: LoopPhase) {
        state.message_queue = Some(holt_proto::MessageQueue {
            goal_activity: Some(holt_proto::GoalActivity {
                generation: Some(generation.into()),
                phase,
            }),
            ..Default::default()
        });
    }

    fn pump(visual: &mut gpui::VisualTestContext, runtime: &tokio::runtime::Runtime) {
        for _ in 0..8 {
            runtime.block_on(async { tokio::task::yield_now().await });
            visual.run_until_parked();
        }
    }

    #[gpui::test]
    fn chat_controls_scope_excludes_new_chat_and_mode_drafts(cx: &mut gpui::TestAppContext) {
        let _locale = crate::i18n::tests::locale_lock();
        let mut existing = plain_chat("existing");
        existing.plan_mode = Some(ChatPlanState {
            entry_permission_mode: PermissionMode::AutoReview,
        });
        let (shell, state) = make_shell(cx, vec![existing], Vec::new(), true);
        state.update(cx, |state, _| state.selected_chat = None);
        shell.update(cx, |shell, cx| {
            let pickers = shell.composer.read(cx).pickers().clone();
            pickers.update(cx, |pickers, cx| {
                pickers.provider_mode_draft = true;
                cx.notify();
            });
            assert!(
                shell
                    .render_chat_controls(&Theme::dark(), size(px(1000.0), px(700.0)), cx)
                    .is_none(),
                "the new Chat canvas has no panel even with a Composer Mode draft"
            );
        });
        let (_view, visual) = cx.add_window_view(|_, cx| {
            let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
            ControlsView {
                shell: shell.clone(),
                _observe,
            }
        });
        assert!(visual.debug_bounds("chat-controls-trigger").is_none());
        assert!(visual.debug_bounds("chat-controls-panel").is_none());
        assert!(visual.debug_bounds("chat-controls-mode-section").is_none());

        shell.update(cx, |shell, cx| {
            shell.route = Route::Settings(super::super::SettingsSection::General);
            state.update(cx, |state, _| state.selected_chat = Some("existing".into()));
            assert!(
                shell
                    .render_chat_controls(&Theme::dark(), size(px(1000.0), px(700.0)), cx)
                    .is_none(),
                "an existing Chat outside the Chat route has no controls"
            );
        });
    }

    #[gpui::test]
    fn chat_controls_preference_persists_across_chats_restart_and_status_updates(
        cx: &mut gpui::TestAppContext,
    ) {
        let _locale = crate::i18n::tests::locale_lock();
        let dir = tempfile::tempdir().expect("settings tempdir");
        cx.update(|cx| {
            crate::settings::init(crate::settings::UiSettings::default(), dir.path(), cx)
        });
        let (shell, state) = make_shell(
            cx,
            vec![plain_chat("one"), plain_chat("two")],
            Vec::new(),
            false,
        );
        let (_view, visual) = cx.add_window_view(|_, cx| {
            let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
            ControlsView {
                shell: shell.clone(),
                _observe,
            }
        });
        assert!(visual.debug_bounds("chat-controls-trigger").is_some());
        assert!(visual.debug_bounds("chat-controls-panel").is_none());

        let trigger = visual
            .debug_bounds("chat-controls-trigger")
            .expect("Titlebar trigger");
        visual.simulate_click(trigger.center(), Default::default());
        visual.run_until_parked();
        assert!(visual.debug_bounds("chat-controls-panel").is_some());
        assert!(visual.read(|cx| { crate::settings::current(cx).state_card_expanded }));

        // Clicking outside is not a close gesture.
        visual.simulate_click(gpui::point(px(700.0), px(500.0)), Default::default());
        visual.run_until_parked();
        assert!(visual.debug_bounds("chat-controls-panel").is_some());

        // Takeover avoidance is temporary and does not dirty the preference.
        shell.update(visual, |shell, cx| {
            shell.right_pane_expanded = true;
            cx.notify();
        });
        visual.run_until_parked();
        assert!(visual.debug_bounds("chat-controls-trigger").is_some());
        assert!(visual.debug_bounds("chat-controls-panel").is_none());
        assert!(visual.read(|cx| { crate::settings::current(cx).state_card_expanded }));
        shell.update(visual, |shell, cx| {
            shell.right_pane_expanded = false;
            cx.notify();
        });
        visual.run_until_parked();
        assert!(visual.debug_bounds("chat-controls-panel").is_some());

        // The left sidebar being out leaves the icon and the panel.
        shell.update(visual, |shell, cx| {
            shell.settings.sidebar_collapsed = false;
            cx.notify();
        });
        visual.run_until_parked();
        assert!(visual.debug_bounds("chat-controls-trigger").is_some());
        assert!(visual.debug_bounds("chat-controls-panel").is_some());
        assert!(visual.read(|cx| { crate::settings::current(cx).state_card_expanded }));

        // Opening the right pane hides both, and does not write the preference.
        shell.update(visual, |shell, cx| shell.toggle_right_pane(cx));
        visual.run_until_parked();
        assert!(
            visual.debug_bounds("chat-controls-trigger").is_none(),
            "no icon while the right pane is open"
        );
        assert!(visual.debug_bounds("chat-controls-panel").is_none());
        assert!(visual.read(|cx| { crate::settings::current(cx).state_card_expanded }));
        shell.update(visual, |shell, cx| shell.toggle_right_pane(cx));
        visual.run_until_parked();
        assert!(visual.debug_bounds("chat-controls-trigger").is_some());
        assert!(visual.debug_bounds("chat-controls-panel").is_some());

        state.update(visual, |state, cx| {
            state.select_chat(Some("two".into()), cx);
        });
        visual.run_until_parked();
        assert!(visual.debug_bounds("chat-controls-panel").is_some());
        visual.update(|_, cx| crate::settings::flush(cx));
        assert!(crate::settings::UiSettings::load(dir.path()).state_card_expanded);

        let trigger = visual
            .debug_bounds("chat-controls-trigger")
            .expect("Titlebar trigger closes the panel");
        visual.simulate_click(trigger.center(), Default::default());
        visual.run_until_parked();
        assert!(visual.debug_bounds("chat-controls-panel").is_none());
        visual.update(|_, cx| crate::settings::flush(cx));
        assert!(!crate::settings::UiSettings::load(dir.path()).state_card_expanded);

        // A later live-state frame neither opens the panel nor adds a
        // closed-state Goal surface.
        state.update(visual, |state, cx| {
            state.chats[1].goal = Some(goal(GoalStatus::Active, "goal-two"));
            set_phase(state, "goal-two", LoopPhase::Working);
            cx.notify();
        });
        visual.run_until_parked();
        assert!(visual.debug_bounds("chat-controls-trigger").is_some());
        assert!(visual.debug_bounds("chat-controls-goal-section").is_none());
        assert!(visual.debug_bounds("chat-controls-panel").is_none());
        assert!(!visual.read(|cx| { crate::settings::current(cx).state_card_expanded }));
    }

    #[gpui::test]
    fn chat_controls_titlebar_icon_is_ordered_and_opens_mode_goal_todo_panel(
        cx: &mut gpui::TestAppContext,
    ) {
        let _locale = crate::i18n::tests::locale_lock();
        let mut chat = plain_chat("controls");
        chat.provider_mode = true;
        chat.goal = Some(goal(GoalStatus::Blocked, "blocked-goal"));
        let (shell, state) = make_shell(cx, vec![chat], todo_transcript(long_todos()), false);
        state.update(cx, |state, _| {
            set_phase(state, "blocked-goal", LoopPhase::Blocked)
        });
        #[cfg(target_os = "macos")]
        shell.update(cx, |shell, _| {
            shell.external_apps = vec![super::super::external_apps::ExternalApp::Finder];
        });
        // The middle zone: arm the standing process watch and feed it a
        // frame so Background renders between Changes and the state zone.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let engine = Arc::new(BackgroundEngine::default());
        attach_background_engine(&state, engine.clone(), &runtime, cx);
        let (_view, visual) = cx.add_window_view(|_, cx| {
            let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
            ControlsView {
                shell: shell.clone(),
                _observe,
            }
        });
        pump(visual, &runtime);
        engine.push_background_frame(vec![
            workflow_row("panel-run", "controls", "panel sweep", 2, 500, 1_000),
            process_row(
                "panel-proc",
                "controls",
                "sleep 30",
                Some(12),
                true,
                None,
                2_000,
            ),
        ]);
        pump(visual, &runtime);

        let trigger = visual
            .debug_bounds("chat-controls-trigger")
            .expect("Titlebar trigger");
        let terminal = visual
            .debug_bounds("toggle-terminal")
            .expect("terminal toggle");
        assert!(trigger.origin.x < terminal.origin.x);
        #[cfg(target_os = "macos")]
        {
            let opener = visual
                .debug_bounds("open-with-trigger")
                .expect("external app opener");
            assert!(opener.origin.x < trigger.origin.x);
        }
        assert!(visual.debug_bounds("chat-controls-panel").is_none());
        assert!(visual.debug_bounds("chat-controls-mode-section").is_none());
        assert!(visual.debug_bounds("chat-controls-goal-section").is_none());
        assert!(visual.debug_bounds("chat-controls-todo-section").is_none());
        assert!(visual.debug_bounds("goal-card-pill").is_none());
        assert!(visual.debug_bounds("todo-capsule-pill").is_none());

        visual.simulate_click(trigger.center(), Default::default());
        visual.run_until_parked();
        let mode = visual
            .debug_bounds("chat-controls-mode-section")
            .expect("Mode section");
        let goal = visual
            .debug_bounds("chat-controls-goal-section")
            .expect("Goal section");
        let todo = visual
            .debug_bounds("chat-controls-todo-section")
            .expect("Todo section");
        assert!(mode.origin.y < goal.origin.y && goal.origin.y < todo.origin.y);
        // No title bar: the first zone starts at the panel's top edge (the
        // 1px border aside) instead of below a "Chat Controls" header.
        let panel = visual.debug_bounds("chat-controls-panel").expect("panel");
        let changes = visual
            .debug_bounds("chat-controls-changes-section")
            .expect("Changes section");
        assert!(
            changes.origin.y <= panel.origin.y + px(2.0),
            "no header above the first zone: changes {:?} panel {:?}",
            changes,
            panel
        );
        // Three zones, top to bottom: the checkout's Changes, the chat's
        // Background work, then the conversation's own state.
        let background = visual
            .debug_bounds("chat-controls-background-section")
            .expect("Background section renders for the fed frame");
        assert!(
            changes.bottom() <= background.origin.y,
            "Background follows Changes"
        );
        // Provider Mode and a Goal never share a chat; the pair only pins
        // the whole order in one pass. The state zone is last and holds
        // every section stacked into it.
        let state = visual
            .debug_bounds("chat-controls-zone-state")
            .expect("state zone");
        assert!(
            background.bottom() <= state.origin.y,
            "the state zone is last: background {:?} state {:?}",
            background,
            state
        );
        for (what, section) in [("Mode", mode), ("Goal", goal), ("Todo", todo)] {
            assert!(
                section.origin.y >= state.origin.y && section.bottom() <= state.bottom(),
                "{what} section inside the state zone: {what:?} {:?} state {:?}",
                section,
                state
            );
        }
        assert!(visual.debug_bounds("chat-controls-zone-changes").is_some());
        assert!(
            visual
                .debug_bounds("chat-controls-zone-background")
                .is_some()
        );
        assert!(
            visual
                .debug_bounds("chat-controls-background-count")
                .is_none()
        );
        assert!(
            visual
                .debug_bounds(bg_selector("act", "panel-run"))
                .is_some(),
            "the workflow row renders in the panel"
        );
        assert!(
            visual
                .debug_bounds(bg_selector("act", "panel-proc"))
                .is_some(),
            "the process row renders in the panel"
        );
    }

    /// A zone with nothing to show leaves neither a group nor a rule, and
    /// the state zone stacks whichever of Mode / Goal / Todo the chat has.
    /// Goal turns are ordinary turns and may write todos, so a Goal and a
    /// Todo list do coexist; Plan Mode and a Goal never do.
    #[gpui::test]
    fn chat_controls_zones_hide_when_empty_and_stack_the_chat_state(cx: &mut gpui::TestAppContext) {
        let _locale = crate::i18n::tests::locale_lock();
        let (shell, state) = make_shell(cx, vec![plain_chat("zones")], Vec::new(), true);
        let (_view, visual) = cx.add_window_view(|_, cx| {
            let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
            ControlsView {
                shell: shell.clone(),
                _observe,
            }
        });
        type Bounds = gpui::Bounds<gpui::Pixels>;
        fn inside(outer: Bounds, inner: Bounds) -> bool {
            inner.origin.x >= outer.origin.x
                && inner.origin.y >= outer.origin.y
                && inner.right() <= outer.right()
                && inner.bottom() <= outer.bottom()
        }
        fn zone(visual: &mut gpui::VisualTestContext, selector: &'static str) -> Bounds {
            visual.debug_bounds(selector).expect(selector)
        }
        fn section(visual: &mut gpui::VisualTestContext, selector: &'static str) -> Bounds {
            visual.debug_bounds(selector).expect(selector)
        }
        fn change_chat(
            visual: &mut gpui::VisualTestContext,
            state: &gpui::Entity<AppState>,
            edit: impl FnOnce(&mut Chat),
        ) {
            state.update(visual, |state, cx| {
                edit(&mut state.chats[0]);
                cx.notify();
            });
            visual.run_until_parked();
        }

        // A plain chat: Changes is the only zone.
        assert!(visual.debug_bounds("chat-controls-zone-changes").is_some());
        assert!(
            visual
                .debug_bounds("chat-controls-zone-background")
                .is_none()
        );
        assert!(visual.debug_bounds("chat-controls-zone-state").is_none());

        // A Goal opens the state zone below Changes. With no Background rows
        // the Background zone stays absent, so nothing sits between them.
        change_chat(visual, &state, |chat| {
            chat.goal = Some(goal(GoalStatus::Active, "zones-goal"));
        });
        let changes = zone(visual, "chat-controls-zone-changes");
        let state_zone = zone(visual, "chat-controls-zone-state");
        assert!(
            changes.bottom() <= state_zone.origin.y,
            "state zone below Changes"
        );
        assert!(
            visual
                .debug_bounds("chat-controls-zone-background")
                .is_none()
        );
        assert!(inside(
            state_zone,
            section(visual, "chat-controls-goal-section")
        ));
        assert!(visual.debug_bounds("chat-controls-mode-section").is_none());
        assert!(visual.debug_bounds("chat-controls-todo-section").is_none());

        // A Todo list joins the Goal inside the same zone, below it.
        state.update(visual, |state, cx| {
            state.transcript = todo_transcript(long_todos());
            cx.notify();
        });
        visual.run_until_parked();
        let state_zone = zone(visual, "chat-controls-zone-state");
        let goal = section(visual, "chat-controls-goal-section");
        let todo = section(visual, "chat-controls-todo-section");
        assert!(goal.bottom() <= todo.origin.y, "Goal above Todo");
        assert!(inside(state_zone, goal) && inside(state_zone, todo));

        // Plan Mode takes the Goal's place: Mode above the same Todo list,
        // and no Goal section or leftover slot.
        change_chat(visual, &state, |chat| {
            chat.goal = None;
            chat.plan_mode = Some(ChatPlanState {
                entry_permission_mode: PermissionMode::AutoReview,
            });
        });
        let state_zone = zone(visual, "chat-controls-zone-state");
        let mode = section(visual, "chat-controls-mode-section");
        let todo = section(visual, "chat-controls-todo-section");
        assert!(mode.bottom() <= todo.origin.y, "Mode above Todo");
        assert!(inside(state_zone, mode) && inside(state_zone, todo));
        assert!(visual.debug_bounds("chat-controls-goal-section").is_none());

        // With nothing left of the chat's state the zone is gone again.
        change_chat(visual, &state, |chat| chat.plan_mode = None);
        state.update(visual, |state, cx| {
            state.transcript = Vec::new();
            cx.notify();
        });
        visual.run_until_parked();
        assert!(visual.debug_bounds("chat-controls-zone-state").is_none());
        assert!(visual.debug_bounds("chat-controls-zone-changes").is_some());
    }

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
        visual
            .simulate_prompt_answer(t!("sidebar_spaces.state_card.clear_confirm_action").as_ref());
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
    fn chat_controls_goal_resume_arm_lapses_and_clears_on_a_chat_switch(
        cx: &mut gpui::TestAppContext,
    ) {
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

    #[gpui::test]
    fn chat_controls_small_window_reduced_motion_and_both_themes_drop_old_cards(
        cx: &mut gpui::TestAppContext,
    ) {
        let _locale = crate::i18n::tests::locale_lock();
        let mut chat = plain_chat("layout-chat");
        chat.goal = Some(goal(GoalStatus::Active, "layout-goal"));
        chat.goal.as_mut().expect("Goal").text = "a very long objective ".repeat(120);
        let todos = (0..20)
            .map(|index| TodoCardItem {
                title: format!("{index}: {}", "long task title ".repeat(12)),
                status: if index == 19 {
                    TodoItemStatus::InProgress
                } else {
                    TodoItemStatus::Pending
                },
            })
            .collect();
        let (shell, state) = make_shell(cx, vec![chat], todo_transcript(todos), true);
        state.update(cx, |state, _| {
            set_phase(state, "layout-goal", LoopPhase::Working)
        });
        shell.update(cx, |shell, _| {
            shell.file_tree_visible = false;
        });
        cx.update(|cx| {
            cx.set_global(Theme::light());
            crate::motion::set_reduced_motion(cx, true);
        });
        // TASK-04: arm the standing process watch before mounting so the
        // background row can join the small-window assertions below.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let engine = Arc::new(BackgroundEngine::default());
        attach_background_engine(&state, engine.clone(), &runtime, cx);
        let (_view, visual) = cx.add_window_view(|_, cx| {
            let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
            ControlsView {
                shell: shell.clone(),
                _observe,
            }
        });
        visual.simulate_resize(size(px(520.0), px(360.0)));
        visual.run_until_parked();
        let panel = visual
            .debug_bounds("chat-controls-panel")
            .expect("panel remains usable at a small size");
        assert!(panel.size.width <= px(280.0));
        assert!(panel.origin.x >= px(0.0));
        assert!(panel.origin.y >= px(0.0));
        assert!(panel.bottom() <= px(360.0));
        assert!(visual.debug_bounds("chat-controls-body").is_some());
        assert!(visual.debug_bounds("chat-controls-todo-toggle").is_some());
        for old in [
            "goal-card",
            "goal-card-pill",
            "mode-card",
            "todo-capsule-pill",
            "todo-capsule-card",
        ] {
            assert!(visual.debug_bounds(old).is_none(), "old surface {old}");
        }

        // A long background command at this size, in the light theme, under
        // reduced motion: the row truncates inside the panel like every
        // other section's long text.
        pump(visual, &runtime);
        let long_name = format!(
            "{}--x={}",
            "truncated-command-segment-".repeat(10),
            "b".repeat(60)
        );
        let mut row = process_row(
            "tight",
            "layout-chat",
            "npm run dev",
            Some(3),
            true,
            None,
            1_000,
        );
        row["name"] = serde_json::Value::String(long_name);
        engine.push_background_frame(vec![row]);
        pump(visual, &runtime);
        let name = visual
            .debug_bounds("chat-controls-bg-name-tight")
            .expect("the background row renders at the small size");
        assert!(
            name.origin.x >= panel.origin.x
                && name.origin.x + name.size.width <= panel.origin.x + panel.size.width,
            "the name truncates inside the panel: name {:?} panel {:?}",
            name,
            panel
        );

        visual.update(|_, cx| {
            cx.set_global(Theme::dark());
            cx.refresh_windows();
        });
        visual.run_until_parked();
        assert!(visual.debug_bounds("chat-controls-panel").is_some());
        assert!(visual.read(crate::motion::reduced_motion));
    }

    #[test]
    fn chat_controls_layout_avoidance_is_temporary_and_bounded() {
        assert!(!chat_controls_panel_expanded(false, false, true, 800.0));
        assert!(chat_controls_panel_expanded(true, false, true, 800.0));
        assert!(!chat_controls_panel_expanded(true, true, true, 800.0));
        // An open right pane hides the panel at any width. The left sidebar
        // is not an input here.
        assert!(!chat_controls_panel_expanded(true, false, false, 800.0));
        assert!(!chat_controls_panel_expanded(true, false, false, 10_000.0));
        // The panel shows only where it fits beside a conversation of at
        // least CHAT_PANEL_MIN; the content it pushes aside keeps that floor.
        let narrowest = CHAT_PANEL_MIN + MIN_PANEL_WIDTH;
        assert!(!chat_controls_panel_expanded(true, false, true, 200.0));
        assert!(!chat_controls_panel_expanded(
            true,
            false,
            true,
            narrowest - 1.0
        ));
        assert!(chat_controls_panel_expanded(true, false, true, narrowest));
        assert_eq!(chat_controls_panel_width(800.0), PANEL_WIDTH);
        assert_eq!(chat_controls_panel_width(CHAT_PANEL_MIN + 200.0), 200.0);
        assert_eq!(chat_controls_panel_width(narrowest), MIN_PANEL_WIDTH);
        // The window's height minus the chrome — no title bar to pay for.
        assert_eq!(chat_controls_body_max_height(200.0), 126.0);
        assert_eq!(chat_controls_body_max_height(360.0), 286.0);
        assert_eq!(chat_controls_body_max_height(2000.0), PANEL_MAX_BODY_HEIGHT);
    }

    /// The panel never covers the conversation: while it shows, the
    /// transcript and the composer dock give up its width plus the side
    /// margin and shift left; closing it hands the width back. A column too
    /// narrow to spare that hides the panel — the content takes the whole
    /// column again — without touching the saved open preference.
    #[gpui::test]
    fn chat_controls_open_panel_pushes_the_conversation_aside(cx: &mut gpui::TestAppContext) {
        let _locale = crate::i18n::tests::locale_lock();
        cx.update(|cx| {
            cx.set_global(Theme::default());
            // The inset settles at once; the tween itself runs on real time.
            crate::motion::set_reduced_motion(cx, true);
        });
        let mut chat = plain_chat("shift");
        chat.goal = Some(goal(GoalStatus::Active, "shift-goal"));
        let state = cx.new(|_| {
            let mut state = AppState::new();
            state.selected_chat = Some(chat.id.clone());
            state.chats = vec![chat];
            state.transcript = todo_transcript(long_todos());
            state
        });
        let (shell, visual) = cx.add_window_view(|_, cx| {
            let mut shell = Shell::new(
                state.clone(),
                crate::state::EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            );
            shell.debug_gate = Some(crate::state::GatePhase::Ready);
            // Chat Controls are offered only with the sidebar collapsed.
            shell.settings.sidebar_collapsed = true;
            shell
        });
        visual.simulate_resize(size(px(1280.0), px(800.0)));
        visual.run_until_parked();

        type Bounds = gpui::Bounds<gpui::Pixels>;
        type Visual<'a> = &'a mut gpui::VisualTestContext;
        fn bounds(visual: Visual, selector: &'static str, what: &'static str) -> Bounds {
            visual.debug_bounds(selector).expect(what)
        }
        fn width(bounds: Bounds) -> f32 {
            f32::from(bounds.size.width)
        }
        fn center_x(bounds: Bounds) -> f32 {
            f32::from(bounds.center().x)
        }
        fn click_trigger(visual: Visual) {
            let trigger = bounds(visual, "chat-controls-trigger", "Titlebar trigger");
            visual.simulate_click(trigger.center(), Default::default());
            visual.run_until_parked();
        }
        fn near(a: f32, b: f32) -> bool {
            (a - b).abs() < 0.5
        }

        // Closed: the content owns the whole column.
        let closed_width = width(bounds(
            visual,
            "conversation-content",
            "conversation content",
        ));
        assert!(near(
            closed_width,
            width(bounds(visual, "chat-dropzone", "conversation column"))
        ));
        let closed_center = center_x(bounds(visual, "composer-column", "composer"));
        assert!(visual.debug_bounds("chat-controls-panel").is_none());

        // Opened from the Titlebar icon: the content gives up exactly the
        // panel plus its margin, so nothing lies under the panel.
        click_trigger(visual);
        let panel = bounds(visual, "chat-controls-panel", "panel");
        let pushed = bounds(visual, "conversation-content", "conversation content");
        assert!(near(
            closed_width - width(pushed),
            width(panel) + PANEL_SIDE_MARGIN
        ));
        assert!(pushed.right() <= panel.left(), "{pushed:?} vs {panel:?}");
        let shifted = bounds(visual, "composer-column", "composer");
        assert!(shifted.right() <= panel.left(), "{shifted:?} vs {panel:?}");
        assert!(
            center_x(shifted) < closed_center,
            "the composer shifts left"
        );
        assert!(shell.read_with(visual, |shell, _| shell.settings.state_card_expanded));

        // Closed again: the width comes back.
        click_trigger(visual);
        assert!(visual.debug_bounds("chat-controls-panel").is_none());
        assert!(near(
            width(bounds(
                visual,
                "conversation-content",
                "conversation content"
            )),
            closed_width
        ));
        assert!(near(
            center_x(bounds(visual, "composer-column", "composer")),
            closed_center
        ));

        // Reopened, then the window narrows past what the column can spare:
        // the panel hides and the content takes the column back, while the
        // open preference stays set.
        click_trigger(visual);
        assert!(visual.debug_bounds("chat-controls-panel").is_some());
        visual.simulate_resize(size(px(500.0), px(800.0)));
        visual.run_until_parked();
        assert!(
            visual.debug_bounds("chat-controls-panel").is_none(),
            "a column that cannot spare the panel hides it"
        );
        assert!(near(
            width(bounds(
                visual,
                "conversation-content",
                "conversation content"
            )),
            width(bounds(visual, "chat-dropzone", "conversation column"))
        ));
        assert!(shell.read_with(visual, |shell, _| shell.settings.state_card_expanded));

        // Widening again brings the panel back, pushing the content aside.
        visual.simulate_resize(size(px(1280.0), px(800.0)));
        visual.run_until_parked();
        let panel = bounds(visual, "chat-controls-panel", "panel returns");
        assert!(
            bounds(visual, "conversation-content", "conversation content").right() <= panel.left()
        );
    }

    /// With motion on, the push-aside is a slide rather than a jump: the
    /// flip arms the resize tween from the inset on screen — the closed
    /// layout when the panel opens, the pushed one when it closes — and the
    /// layout lands exactly on the target once the curve is over. The
    /// reduced-motion companion above pins the settled geometry itself.
    #[gpui::test]
    fn chat_controls_open_panel_slides_the_conversation_aside(cx: &mut gpui::TestAppContext) {
        let _locale = crate::i18n::tests::locale_lock();
        cx.update(|cx| cx.set_global(Theme::default()));
        let mut chat = plain_chat("slide");
        chat.goal = Some(goal(GoalStatus::Active, "slide-goal"));
        let state = cx.new(|_| {
            let mut state = AppState::new();
            state.selected_chat = Some(chat.id.clone());
            state.chats = vec![chat];
            state
        });
        let (shell, visual) = cx.add_window_view(|_, cx| {
            let mut shell = Shell::new(
                state.clone(),
                crate::state::EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            );
            shell.debug_gate = Some(crate::state::GatePhase::Ready);
            // Chat Controls are offered only with the sidebar collapsed.
            shell.settings.sidebar_collapsed = true;
            shell
        });
        visual.simulate_resize(size(px(1280.0), px(800.0)));
        visual.run_until_parked();

        fn width(visual: &mut gpui::VisualTestContext, selector: &'static str) -> f32 {
            f32::from(visual.debug_bounds(selector).expect(selector).size.width)
        }
        fn near(a: f32, b: f32) -> bool {
            (a - b).abs() < 0.5
        }
        /// Flip the open preference and read the arming frame in one pass,
        /// so no wall time can pass between arming the tween and reading it:
        /// what the frame shows, and the tween's endpoints.
        fn flip(
            shell: &gpui::Entity<Shell>,
            visual: &mut gpui::VisualTestContext,
            expanded: bool,
        ) -> (f32, f32, Option<(f32, f32)>) {
            shell.update(visual, |shell, cx| {
                let before = shell.chat_controls_inset;
                shell.set_chat_controls_expanded(expanded, cx);
                let shown = shell.chat_controls_inset_now(cx);
                (
                    before,
                    shown,
                    shell.active_tween_endpoints(shell.chat_controls_inset_tween),
                )
            })
        }
        /// Let the resize curve run out on the wall clock, then lay out
        /// another frame (the test platform delivers no animation frames).
        fn settle(shell: &gpui::Entity<Shell>, visual: &mut gpui::VisualTestContext) {
            std::thread::sleep(
                motion::RESIZE.total().mul_f32(motion::speed_scale())
                    + std::time::Duration::from_millis(40),
            );
            shell.update(visual, |_, cx| cx.notify());
            visual.run_until_parked();
        }
        fn inset(shell: &gpui::Entity<Shell>, visual: &mut gpui::VisualTestContext) -> f32 {
            shell.read_with(visual, |shell, _| shell.chat_controls_inset)
        }

        let closed = width(visual, "conversation-content");
        assert!(visual.debug_bounds("chat-controls-panel").is_none());

        // Opening arms the tween from the closed layout; the arming frame
        // still lays the content out where it was.
        let (before, shown, endpoints) = flip(&shell, visual, true);
        assert_eq!(before, 0.0);
        let (from, to) = endpoints.expect("opening arms a tween");
        assert_eq!((from, to), (0.0, PANEL_WIDTH + PANEL_SIDE_MARGIN));
        assert!(near(shown, 0.0), "the arming frame shows {shown}");
        // Past the curve the next frame lands exactly on the target.
        settle(&shell, visual);
        let panel = width(visual, "chat-controls-panel");
        let pushed = width(visual, "conversation-content");
        assert!(near(closed - pushed, panel + PANEL_SIDE_MARGIN));
        assert_eq!(inset(&shell, visual), to);

        // Closing arms from the pushed layout and hands the width back.
        let (before, shown, endpoints) = flip(&shell, visual, false);
        assert!(near(before, to));
        let (from, to) = endpoints.expect("closing arms a tween");
        assert!(near(from, before) && to == 0.0);
        assert!(near(shown, before), "the arming frame shows {shown}");
        settle(&shell, visual);
        assert!(near(width(visual, "conversation-content"), closed));
        assert!(visual.debug_bounds("chat-controls-panel").is_none());

        // Leaving the Chat view drops even a mid-flight tween, and coming
        // back settles onto the target with the preference still open,
        // instead of replaying the opening.
        let (_, _, endpoints) = flip(&shell, visual, true);
        assert!(endpoints.is_some(), "reopening arms a tween");
        state.update(visual, |state, cx| {
            state.selected_chat = None;
            cx.notify();
        });
        visual.run_until_parked();
        assert_eq!(inset(&shell, visual), 0.0);
        assert!(
            shell.read_with(visual, |shell, _| shell.chat_controls_inset_tween.is_none()),
            "no Chat view, nothing left to animate"
        );
        state.update(visual, |state, cx| {
            state.select_chat(Some("slide".into()), cx)
        });
        visual.run_until_parked();
        assert!(visual.debug_bounds("chat-controls-panel").is_some());
        assert!(near(
            inset(&shell, visual),
            width(visual, "chat-controls-panel") + PANEL_SIDE_MARGIN
        ));
        assert!(
            shell.read_with(visual, |shell, _| shell.chat_controls_inset_tween.is_none()),
            "a view that is just mounting does not replay the opening"
        );
    }

    // ---- Changes summary ----

    use futures::StreamExt as _;
    use futures::channel::mpsc;

    /// A git-detected space row. `git` maps to `git_detected`, stamped live
    /// by the engine's `WatchWorkspaceGitStatus` — the summary's gate.
    fn space_row(id: &str, path: &str, git: bool) -> holt_proto::Space {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "deviceId": "test-device",
            "path": path,
            "gitDetected": git,
            "createdAt": "2026-10-10T00:00:00Z"
        }))
        .expect("valid Space fixture")
    }

    /// A created chat bound to `space_id`, optionally stamped with the
    /// checkout identity the engine pins at creation.
    fn git_chat_row(id: &str, space_id: &str, checkout: Option<&str>, cwd: &str) -> Chat {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "deviceId": "test-device",
            "archived": false,
            "cwd": cwd,
            "checkoutId": checkout,
            "spaceId": space_id,
            "createdAt": "2026-10-10T00:00:00Z"
        }))
        .expect("valid Chat fixture")
    }

    /// One `CheckoutDiff` wire frame. `branch`/`headSha` mirror the engine's
    /// mapping: `None`+`Some` is detached, `None`+`None` is unborn. Stats
    /// default to one modified file, +1 −0, not truncated — override them
    /// with [`with_stats`] where the test reads them.
    fn diff_frame(
        checkout: &str,
        cwd: &str,
        patch: &str,
        branch: Option<&str>,
        head_sha: Option<&str>,
    ) -> serde_json::Value {
        serde_json::json!({
            "checkoutId": checkout,
            "deviceId": "test-device",
            "cwd": cwd,
            "patch": patch,
            "files": [
                { "path": "file0.txt", "status": "modified", "additions": 1, "deletions": 1 }
            ],
            "additions": 1,
            "deletions": 0,
            "truncated": false,
            "branch": branch,
            "headSha": head_sha,
            "checksum": format!("sum-{checkout}-{}", patch.len()),
            "updatedAt": "2026-10-10T00:00:00Z",
        })
    }

    /// The stats a frame variant overrides.
    struct FrameStats {
        files: usize,
        additions: u32,
        deletions: u32,
        truncated: bool,
    }

    fn with_stats(mut frame: serde_json::Value, stats: FrameStats) -> serde_json::Value {
        frame["files"] = (0..stats.files)
            .map(|index| {
                serde_json::json!({
                    "path": format!("file{index}.txt"),
                    "status": "modified",
                    "additions": 1,
                    "deletions": 1,
                })
            })
            .collect::<Vec<_>>()
            .into();
        frame["additions"] = stats.additions.into();
        frame["deletions"] = stats.deletions.into();
        frame["truncated"] = stats.truncated.into();
        frame
    }

    fn snapshot_list(frames: Vec<serde_json::Value>) -> serde_json::Value {
        serde_json::Value::Array(frames)
    }

    /// The engine behind the summary tests: EVERY incoming call is recorded
    /// before dispatch — including the ones it rejects — so a test can prove
    /// the summary never attempted a provider or Turn method. The two
    /// whitelisted methods answer in-memory; everything else is
    /// UnknownMethod. `WATCH_CHECKOUT_DIFFS` streams WITHOUT a pre-sent
    /// opening frame: the test pushes the snapshot when it wants, which is
    /// what makes the Loading state assertable.
    #[derive(Default)]
    struct ChangesEngine {
        calls: Mutex<Vec<(String, serde_json::Value)>>,
        /// One sender per subscriber, beside a weak handle on the token its
        /// stream owns: a subscriber counts only while its stream lives, so
        /// a dropped subscription shows without waiting for a frame.
        diff_txs: Mutex<
            Vec<(
                mpsc::UnboundedSender<serde_json::Value>,
                std::sync::Weak<()>,
            )>,
        >,
    }

    impl ChangesEngine {
        /// Fan one frame out to every live subscriber (the summary's watch
        /// and any open Changes tab each hold one); a dead one's sender goes
        /// with the push that found it.
        fn push_diff_frame(&self, value: serde_json::Value) {
            let mut txs = self.diff_txs.lock().expect("diff txs lock");
            txs.retain(|(tx, _)| tx.unbounded_send(value.clone()).is_ok());
        }

        fn recorded(&self) -> Vec<(String, serde_json::Value)> {
            self.calls.lock().expect("recorded RPC lock").clone()
        }

        fn clear_calls(&self) {
            self.calls.lock().expect("recorded RPC lock").clear();
        }

        /// Live WATCH_CHECKOUT_DIFFS subscribers — a push is only
        /// deterministic once the subscription under test has registered,
        /// and a count of zero says the stream is really gone.
        fn subscribers(&self) -> usize {
            self.diff_txs
                .lock()
                .expect("diff txs lock")
                .iter()
                .filter(|(_, token)| token.strong_count() > 0)
                .count()
        }
    }

    #[async_trait::async_trait]
    impl holt_rpc::RpcService for ChangesEngine {
        async fn handle(
            &self,
            method: &str,
            params: serde_json::Value,
        ) -> Result<holt_rpc::RpcReply, holt_rpc::RpcError> {
            self.calls
                .lock()
                .expect("recorded RPC lock")
                .push((method.to_string(), params.clone()));
            match method {
                methods::WATCH_CHECKOUT_DIFFS => {
                    let (tx, rx) = mpsc::unbounded();
                    let token = Arc::new(());
                    self.diff_txs
                        .lock()
                        .expect("diff txs lock")
                        .push((tx, Arc::downgrade(&token)));
                    Ok(holt_rpc::RpcReply::Stream(
                        rx.boxed()
                            .map(move |value| {
                                // The stream owns the token: it dies with
                                // the stream.
                                let _ = &token;
                                value
                            })
                            .boxed(),
                    ))
                }
                methods::LIST_BRANCHES => holt_rpc::RpcReply::value(&serde_json::json!(["main"])),
                _ => Err(holt_rpc::RpcError::UnknownMethod(method.to_string())),
            }
        }
    }

    fn make_changes_shell(
        cx: &mut gpui::TestAppContext,
        chats: Vec<Chat>,
        spaces: Vec<holt_proto::Space>,
        expanded: bool,
    ) -> (gpui::Entity<Shell>, gpui::Entity<AppState>) {
        cx.update(|cx| cx.set_global(Theme::dark()));
        let state = cx.new(|_| {
            let mut state = AppState::new();
            state.selected_chat = chats.first().map(|chat| chat.id.clone());
            state.chats = chats;
            state.spaces = spaces;
            state
        });
        let shell = cx.new(|cx| {
            let mut shell = Shell::new(
                state.clone(),
                crate::state::EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            );
            shell.route = Route::Chat;
            // Chat Controls are offered only with the sidebar collapsed.
            shell.settings.sidebar_collapsed = true;
            shell.settings.state_card_expanded = expanded;
            shell
        });
        (shell, state)
    }

    fn attach_changes_engine(
        state: &gpui::Entity<AppState>,
        engine: Arc<ChangesEngine>,
        runtime: &tokio::runtime::Runtime,
        cx: &mut gpui::TestAppContext,
    ) {
        let client = {
            let _guard = runtime.enter();
            holt_rpc::memory_client(engine)
        };
        state.update(cx, |state, cx| state.attach_test_engine(client, cx));
    }

    fn mount<'a>(
        shell: &gpui::Entity<Shell>,
        cx: &'a mut gpui::TestAppContext,
    ) -> &'a mut gpui::VisualTestContext {
        let (_view, visual) = cx.add_window_view(|_, cx| {
            let _observe = cx.observe(shell, |_, _, cx| cx.notify());
            ControlsView {
                shell: shell.clone(),
                _observe,
            }
        });
        visual
    }

    fn diff_surfaces(
        shell: &gpui::Entity<Shell>,
        visual: &mut gpui::VisualTestContext,
    ) -> Vec<(u64, String)> {
        shell.read_with(visual, |shell, cx| {
            shell
                .right_surface_rows(cx)
                .into_iter()
                .filter_map(|(surface, title)| match surface {
                    super::super::RightSurface::Diff(id) => Some((id, title.to_string())),
                    _ => None,
                })
                .collect()
        })
    }

    #[test]
    fn chat_controls_changes_summary_states_never_downgrade_to_clean() {
        let _locale = crate::i18n::tests::locale_lock();
        let clean = with_stats(
            diff_frame("co", "/repo", "", Some("main"), Some(&"a".repeat(40))),
            FrameStats {
                files: 0,
                additions: 0,
                deletions: 0,
                truncated: false,
            },
        );
        let clean: CheckoutDiff = serde_json::from_value(clean).expect("clean fixture");
        let dirty = with_stats(
            diff_frame("co", "/repo", "+x\n", Some("main"), Some(&"a".repeat(40))),
            FrameStats {
                files: 2,
                additions: 5,
                deletions: 3,
                truncated: true,
            },
        );
        let dirty: CheckoutDiff = serde_json::from_value(dirty).expect("dirty fixture");

        // Non-Git is a named state — even when a stale resolved frame lingers.
        assert_eq!(
            changes_summary(Some(false), true, None, Some(&dirty)),
            ChangesSummary::NotGit
        );
        // The space row itself still loading is NOT "not a repository" — a
        // git chat must not flash the non-Git state during startup.
        assert_eq!(
            changes_summary(None, false, None, None),
            ChangesSummary::Loading
        );
        // Subscribed, snapshot not yet seen: Loading.
        assert_eq!(
            changes_summary(Some(true), false, None, None),
            ChangesSummary::Loading
        );
        // Snapshot seen, no frame for this checkout: Unwatched — never clean.
        assert_eq!(
            changes_summary(Some(true), true, None, None),
            ChangesSummary::Unwatched
        );
        // A failed subscription names itself, even with frames on hand.
        assert_eq!(
            changes_summary(Some(true), true, Some("boom"), Some(&dirty)),
            ChangesSummary::WatchFailed
        );
        // Clean/Dirty follow the pane's own judgment (empty patch AND files).
        assert_eq!(
            changes_summary(Some(true), true, None, Some(&clean)),
            ChangesSummary::Clean
        );
        assert_eq!(
            changes_summary(Some(true), true, None, Some(&dirty)),
            ChangesSummary::Dirty {
                files: 2,
                additions: 5,
                deletions: 3,
                truncated: true,
            }
        );
    }

    #[test]
    fn chat_controls_changes_branch_label_covers_detached_and_unborn() {
        let _locale = crate::i18n::tests::locale_lock();
        let on_branch = diff_frame(
            "co",
            "/repo",
            "",
            Some("feature/long-name"),
            Some(&"a".repeat(40)),
        );
        let on_branch: CheckoutDiff = serde_json::from_value(on_branch).expect("fixture");
        assert_eq!(
            changes_branch_label(&on_branch).as_deref(),
            Some("feature/long-name")
        );
        let detached = diff_frame("co", "/repo", "", None, Some("1234567abc9999"));
        let detached: CheckoutDiff = serde_json::from_value(detached).expect("fixture");
        let label = changes_branch_label(&detached).expect("detached label");
        assert!(label.contains("Detached"), "label: {label}");
        assert!(label.contains("1234567"), "short sha: {label}");
        assert!(!label.contains("1234567a"), "7 chars only: {label}");
        // Unborn HEAD (empty repo): no branch line at all, never a fabricated
        // branch.
        let unborn = diff_frame("co", "/repo", "", None, None);
        let unborn: CheckoutDiff = serde_json::from_value(unborn).expect("fixture");
        assert_eq!(changes_branch_label(&unborn), None);
    }

    #[test]
    fn chat_controls_changes_identity_label_joins_name_and_branch() {
        let label = |name: Option<&str>, branch: Option<&str>| {
            changes_identity_label(name, branch).map(|label| label.to_string())
        };
        assert_eq!(
            label(Some("holt"), Some("feat/ui-optimization")).as_deref(),
            Some("holt · feat/ui-optimization")
        );
        assert_eq!(
            label(Some("holt"), None).as_deref(),
            Some("holt"),
            "an unborn repository names its project and nothing else"
        );
        assert_eq!(
            label(None, Some("main")).as_deref(),
            Some("main"),
            "no stray separator before the name arrives"
        );
        assert_eq!(label(None, None), None);
    }

    #[gpui::test]
    fn chat_controls_changes_leads_with_the_name_the_sidebar_shows(cx: &mut gpui::TestAppContext) {
        let mut space = space_row("repo-space", "/work/ai-recruit/frontend", true);
        space.name = Some("frontend-dev".into());
        let (shell, _state) = make_changes_shell(
            cx,
            vec![git_chat_row(
                "repo-chat",
                "repo-space",
                Some("checkout-1"),
                "/work/ai-recruit/frontend",
            )],
            vec![space],
            true,
        );
        shell.read_with(cx, |shell, cx| {
            let state = shell.state.read(cx);
            let chat = state.selected_chat_row().expect("the selected chat");
            assert_eq!(
                chat_space_name(chat, state).as_deref(),
                Some("frontend-dev"),
                "the project's own name, not its folder"
            );
        });
    }

    #[test]
    fn chat_controls_changes_stat_text_groups_the_totals() {
        assert_eq!(
            changes_stat_text(22_000, 10_767),
            ("+22,000".to_string(), "-10,767".to_string())
        );
        assert_eq!(
            changes_stat_text(0, 36),
            ("+0".to_string(), "-36".to_string())
        );
        assert_eq!(
            changes_stat_text(1_050_000, u32::MAX),
            ("+1,050,000".to_string(), "-4,294,967,295".to_string())
        );
    }

    #[gpui::test]
    fn chat_controls_changes_summary_shows_live_branch_and_diff_stats(
        cx: &mut gpui::TestAppContext,
    ) {
        let _locale = crate::i18n::tests::locale_lock();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let engine = Arc::new(ChangesEngine::default());
        let (shell, state) = make_changes_shell(
            cx,
            vec![git_chat_row(
                "repo-chat",
                "repo-space",
                Some("checkout-1"),
                "/repo",
            )],
            vec![space_row("repo-space", "/repo", true)],
            true,
        );
        attach_changes_engine(&state, engine.clone(), &runtime, cx);
        let visual = mount(&shell, cx);
        pump(visual, &runtime);
        assert_eq!(engine.subscribers(), 1, "the summary subscribed");

        // Subscribed but the opening snapshot has not landed: Loading, no
        // clickable entry, no branch line.
        assert!(
            visual
                .debug_bounds("chat-controls-changes-section")
                .is_some()
        );
        assert!(
            visual
                .debug_bounds("chat-controls-changes-status")
                .is_some()
        );
        assert!(visual.debug_bounds("chat-controls-changes-open").is_none());
        assert!(
            visual
                .debug_bounds("chat-controls-changes-branch")
                .is_none()
        );
        assert!(
            visual
                .debug_bounds("chat-controls-changes-additions")
                .is_none(),
            "a status shows no totals"
        );
        let status = visual
            .debug_bounds("chat-controls-changes-status")
            .expect("status row");
        assert_eq!(
            status.size.height,
            px(CHANGES_ROW_HEIGHT),
            "a status fills the row's one-line shape"
        );

        // Opening list snapshot: live branch + dirty stats.
        engine.push_diff_frame(snapshot_list(vec![with_stats(
            diff_frame(
                "checkout-1",
                "/repo",
                "+added\n",
                Some("feature/x"),
                Some(&"a".repeat(40)),
            ),
            FrameStats {
                files: 2,
                additions: 5,
                deletions: 3,
                truncated: false,
            },
        )]));
        pump(visual, &runtime);
        assert!(visual.debug_bounds("chat-controls-changes-open").is_some());
        assert!(
            visual
                .debug_bounds("chat-controls-changes-branch")
                .is_some(),
            "the live branch line renders"
        );
        assert!(
            visual
                .debug_bounds("chat-controls-changes-truncated")
                .is_none()
        );
        // One row: the branch sits in the entry, the totals at its right
        // end — and the row that was Loading is the row that is Dirty, in
        // the same place at the same height.
        let row = visual
            .debug_bounds("chat-controls-changes-open")
            .expect("the row is the entry");
        assert_eq!(row.size.height, px(CHANGES_ROW_HEIGHT));
        assert_eq!(
            row.origin.y, status.origin.y,
            "Loading → Dirty moves nothing but the content"
        );
        let branch = visual
            .debug_bounds("chat-controls-changes-branch")
            .expect("the branch sits in the row");
        let additions = visual
            .debug_bounds("chat-controls-changes-additions")
            .expect("the additions total");
        let deletions = visual
            .debug_bounds("chat-controls-changes-deletions")
            .expect("the deletions total");
        for part in [&branch, &additions, &deletions] {
            assert!(
                part.is_contained_within(&row),
                "{part:?} outside the row {row:?}"
            );
        }
        assert!(
            branch.right() <= additions.origin.x && additions.right() <= deletions.origin.x,
            "the branch, then the totals"
        );
        assert!(
            row.right() - deletions.right() <= px(CHANGES_ROW_PADDING + 2.0),
            "the totals end at the row's right edge: row {row:?} deletions {deletions:?}"
        );
        shell.read_with(visual, |shell, _| {
            let diff = shell.chat_controls_changes.first().expect("folded frame");
            assert_eq!(diff.branch.as_deref(), Some("feature/x"));
            assert_eq!(diff.additions, 5);
            assert_eq!(diff.deletions, 3);
            assert_eq!(diff.files.len(), 2);
            assert!(!diff.truncated);
        });

        // A single-frame upsert with a detached HEAD: the branch line stays
        // (now the Detached + short-sha form — the pure label tests prove the
        // text) and the truncated badge appears.
        let detached_sha: String = "1234567".to_string() + &"a".repeat(33);
        assert_eq!(detached_sha.len(), 40, "full sha hex");
        engine.push_diff_frame(with_stats(
            diff_frame(
                "checkout-1",
                "/repo",
                "+added\n",
                None,
                Some(detached_sha.as_str()),
            ),
            FrameStats {
                files: 2,
                additions: 5,
                deletions: 3,
                truncated: true,
            },
        ));
        pump(visual, &runtime);
        assert!(
            visual
                .debug_bounds("chat-controls-changes-branch")
                .is_some()
        );
        assert!(
            visual
                .debug_bounds("chat-controls-changes-truncated")
                .is_some(),
            "the truncated marker renders with the frame's flag"
        );
        shell.read_with(visual, |shell, _| {
            let diff = shell.chat_controls_changes.first().expect("folded frame");
            assert_eq!(diff.branch, None, "detached");
            assert_eq!(diff.head_sha.as_deref(), Some(detached_sha.as_str()));
        });

        // The snapshot replaces the fold: a clean frame shows the clean state
        // (still openable — the empty diff is a real surface) and the
        // truncated badge and detached branch line drop.
        engine.push_diff_frame(snapshot_list(vec![with_stats(
            diff_frame(
                "checkout-1",
                "/repo",
                "",
                Some("feature/x"),
                Some(&"a".repeat(40)),
            ),
            FrameStats {
                files: 0,
                additions: 0,
                deletions: 0,
                truncated: false,
            },
        )]));
        pump(visual, &runtime);
        assert!(
            visual.debug_bounds("chat-controls-changes-open").is_some(),
            "clean still offers the (empty) diff"
        );
        assert!(
            visual
                .debug_bounds("chat-controls-changes-additions")
                .is_some()
                && visual
                    .debug_bounds("chat-controls-changes-deletions")
                    .is_some(),
            "a clean tree keeps both totals, at zero"
        );
        assert!(
            visual
                .debug_bounds("chat-controls-changes-truncated")
                .is_none()
        );

        // An identity-only frame — a same-commit branch switch: checksum,
        // patch, HEAD and stats unchanged, only the branch moved. The fold
        // is keyed on the checkout, not the checksum, so the label follows.
        let clean_sha = "a".repeat(40);
        let on_clean = diff_frame(
            "checkout-1",
            "/repo",
            "",
            Some("feature/x"),
            Some(clean_sha.as_str()),
        );
        let switched = diff_frame(
            "checkout-1",
            "/repo",
            "",
            Some("topic"),
            Some(clean_sha.as_str()),
        );
        assert_eq!(
            switched["checksum"], on_clean["checksum"],
            "fixture: the switch moved no content"
        );
        engine.push_diff_frame(with_stats(
            switched,
            FrameStats {
                files: 0,
                additions: 0,
                deletions: 0,
                truncated: false,
            },
        ));
        pump(visual, &runtime);
        assert!(
            visual
                .debug_bounds("chat-controls-changes-branch")
                .is_some()
        );
        shell.read_with(visual, |shell, _| {
            let diff = shell.chat_controls_changes.first().expect("folded frame");
            assert_eq!(
                diff.branch.as_deref(),
                Some("topic"),
                "the branch line follows an identity-only frame"
            );
            assert!(
                diff.patch.is_empty() && diff.files.is_empty(),
                "the content is untouched"
            );
        });
    }

    #[gpui::test]
    fn chat_controls_changes_click_reuses_canonical_tab_without_stacking(
        cx: &mut gpui::TestAppContext,
    ) {
        let _locale = crate::i18n::tests::locale_lock();
        let dir = tempfile::tempdir().expect("settings tempdir");
        cx.update(|cx| {
            crate::settings::init(crate::settings::UiSettings::default(), dir.path(), cx);
            // The device preference starts expanded, as if the user opened it.
            crate::settings::update(crate::settings::SavePolicy::Immediate, cx, |settings| {
                settings.state_card_expanded = true;
            });
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let engine = Arc::new(ChangesEngine::default());
        let (shell, state) = make_changes_shell(
            cx,
            vec![git_chat_row(
                "repo-chat",
                "repo-space",
                Some("checkout-1"),
                "/repo",
            )],
            vec![space_row("repo-space", "/repo", true)],
            true,
        );
        attach_changes_engine(&state, engine.clone(), &runtime, cx);
        let visual = mount(&shell, cx);
        pump(visual, &runtime);
        engine.push_diff_frame(snapshot_list(vec![diff_frame(
            "checkout-1",
            "/repo",
            "+x\n",
            Some("main"),
            Some(&"a".repeat(40)),
        )]));
        pump(visual, &runtime);
        assert!(diff_surfaces(&shell, visual).is_empty(), "no tabs yet");

        // A pinned commit tab (the History-row click path) pre-exists.
        let commit = holt_proto::GitHistoryCommit {
            sha: "abc1234".into(),
            parent_shas: vec![],
            subject: "the pinned subject".into(),
            author_name: "a".into(),
            author_email: "a@a".into(),
            authored_at: "2026-10-10T00:00:00Z".into(),
            refs: vec![],
        };
        shell.update(visual, |shell, cx| {
            shell.add_commit_diff_surface(commit, cx)
        });
        pump(visual, &runtime);
        let pinned = diff_surfaces(&shell, visual);
        assert_eq!(pinned.len(), 1);
        assert_eq!(
            pinned[0].1, "the pinned subject",
            "commit tab keeps its title"
        );
        let pinned_id = pinned[0].0;

        // A '+'-menu Diff row opens a FRESH working-tree tab. It must never
        // enter the canonical registry — the rejected scope-scan reuse would
        // hijack exactly this tab on the first Changes click.
        shell.update(visual, |shell, cx| shell.add_diff_surface(cx));
        pump(visual, &runtime);
        let rows = diff_surfaces(&shell, visual);
        assert_eq!(rows.len(), 2, "fresh + commit");
        let fresh_id = rows
            .iter()
            .map(|(id, _)| *id)
            .find(|id| *id != pinned_id)
            .expect("the fresh working-tree tab");
        shell.read_with(visual, |shell, cx| {
            assert!(
                !shell.worktree_diff_tabs.values().any(|id| *id == fresh_id),
                "the '+' menu never registers its tab"
            );
            assert!(
                !shell.chat_controls_changes_active(cx),
                "a working-tree tab is showing, but not this row's: no active plate"
            );
        });

        // First click: the canonical working-tree tab opens next to them.
        let open = visual
            .debug_bounds("chat-controls-changes-open")
            .expect("dirty entry renders");
        visual.simulate_click(open.center(), Default::default());
        pump(visual, &runtime);
        let after_first = diff_surfaces(&shell, visual);
        assert_eq!(after_first.len(), 3, "canonical tab added once");
        let canonical_id = after_first
            .iter()
            .map(|(id, _)| *id)
            .find(|id| *id != pinned_id && *id != fresh_id)
            .expect("a new canonical id");
        shell.read_with(visual, |shell, cx| {
            assert_eq!(
                shell.panels.get(&shell.panel_key(cx)).right_active,
                super::super::RightSurface::Diff(canonical_id),
                "the canonical tab is active"
            );
            assert!(
                shell.chat_controls_changes_active(cx),
                "the row takes its active plate while its own tab shows"
            );
        });

        // Repeat clicks re-aim the SAME tab: no stacking. An open right pane
        // hides Chat Controls, so each repeat closes it and the summary
        // hears the frame again before the entry can be clicked.
        let again = snapshot_list(vec![diff_frame(
            "checkout-1",
            "/repo",
            "+x\n",
            Some("main"),
            Some(&"a".repeat(40)),
        )]);
        for _ in 0..2 {
            shell.update(visual, |shell, cx| {
                if shell.right_pane_open(cx) {
                    shell.toggle_right_pane(cx);
                }
            });
            pump(visual, &runtime);
            engine.push_diff_frame(again.clone());
            pump(visual, &runtime);
            let open = visual
                .debug_bounds("chat-controls-changes-open")
                .expect("entry still renders");
            visual.simulate_click(open.center(), Default::default());
            pump(visual, &runtime);
        }
        let after_clicks = diff_surfaces(&shell, visual);
        assert_eq!(after_clicks.len(), 3, "no stacked working-tree tabs");
        assert!(
            after_clicks.iter().any(|(id, _)| *id == canonical_id),
            "the canonical tab survived"
        );
        shell.read_with(visual, |shell, cx| {
            assert_eq!(
                shell.panels.get(&shell.panel_key(cx)).right_active,
                super::super::RightSurface::Diff(canonical_id),
                "every click re-aims the canonical tab, not the '+' one"
            );
            assert_eq!(
                shell.worktree_diff_tabs.get(&shell.panel_key(cx)),
                Some(&canonical_id),
                "the registration points at the reused tab"
            );
            assert!(
                !shell.worktree_diff_tabs.values().any(|id| *id == fresh_id),
                "the '+' tab stays outside the registry"
            );
        });
        // The pinned commit tab is untouched by every click.
        assert!(
            after_clicks
                .iter()
                .any(|(id, title)| *id == pinned_id && title == "the pinned subject"),
            "History/Commit pinned tab unaffected"
        );
        // Opening the diff opened the right pane without touching the
        // persisted Chat Controls preference. The pane hides the panel.
        assert!(visual.debug_bounds("chat-controls-panel").is_none());
        visual.update(|_, cx| crate::settings::flush(cx));
        assert!(
            crate::settings::UiSettings::load(dir.path()).state_card_expanded,
            "the device preference stays expanded"
        );
        // The plate follows what is visible, not the click: another tab
        // showing or the pane closed clears it, and both restore it.
        shell.update(visual, |shell, cx| {
            shell.set_right_active(super::super::RightSurface::Diff(pinned_id), cx)
        });
        pump(visual, &runtime);
        shell.read_with(visual, |shell, cx| {
            assert!(
                !shell.chat_controls_changes_active(cx),
                "the pinned commit tab is showing"
            );
        });
        shell.update(visual, |shell, cx| {
            shell.set_right_active(super::super::RightSurface::Diff(canonical_id), cx)
        });
        pump(visual, &runtime);
        shell.update(visual, |shell, cx| shell.toggle_right_pane(cx));
        pump(visual, &runtime);
        shell.read_with(visual, |shell, cx| {
            assert_eq!(
                shell.resolved_right_active(cx),
                super::super::RightSurface::Diff(canonical_id),
                "premise: the row's tab is still the pane's pick"
            );
            assert!(
                !shell.chat_controls_changes_active(cx),
                "but a closed pane shows nothing"
            );
        });
        shell.update(visual, |shell, cx| shell.toggle_right_pane(cx));
        pump(visual, &runtime);
        shell.read_with(visual, |shell, cx| {
            assert!(
                shell.chat_controls_changes_active(cx),
                "the pane shows the row's tab again"
            );
        });

        // Closing the canonical tab clears the registration, so the next
        // click opens a FRESH tab instead of re-aiming a dead id.
        shell.update_in(visual, |shell, window, cx| {
            shell.close_right_surface(super::super::RightSurface::Diff(canonical_id), window, cx);
        });
        pump(visual, &runtime);
        assert_eq!(
            diff_surfaces(&shell, visual).len(),
            2,
            "only the pinned commit and '+' tabs remain"
        );
        shell.read_with(visual, |shell, cx| {
            assert!(
                !shell
                    .worktree_diff_tabs
                    .values()
                    .any(|id| *id == canonical_id),
                "the registration died with its tab"
            );
            assert!(
                !shell.chat_controls_changes_active(cx),
                "and so did the active plate"
            );
        });
        shell.update(visual, |shell, cx| {
            if shell.right_pane_open(cx) {
                shell.toggle_right_pane(cx);
            }
        });
        pump(visual, &runtime);
        engine.push_diff_frame(again.clone());
        pump(visual, &runtime);
        let open = visual
            .debug_bounds("chat-controls-changes-open")
            .expect("entry still renders after the tab closed");
        visual.simulate_click(open.center(), Default::default());
        pump(visual, &runtime);
        let reopened = diff_surfaces(&shell, visual);
        assert_eq!(reopened.len(), 3, "a fresh canonical tab opened");
        assert!(
            reopened.iter().all(|(id, _)| *id != canonical_id),
            "the dead id was never re-aimed"
        );
    }

    #[gpui::test]
    fn chat_controls_changes_clean_click_opens_the_canonical_empty_diff(
        cx: &mut gpui::TestAppContext,
    ) {
        let _locale = crate::i18n::tests::locale_lock();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let engine = Arc::new(ChangesEngine::default());
        let (shell, state) = make_changes_shell(
            cx,
            vec![git_chat_row(
                "repo-chat",
                "repo-space",
                Some("checkout-1"),
                "/repo",
            )],
            vec![space_row("repo-space", "/repo", true)],
            true,
        );
        attach_changes_engine(&state, engine.clone(), &runtime, cx);
        let visual = mount(&shell, cx);
        pump(visual, &runtime);
        // The opening snapshot is CLEAN (empty patch, no files). The entry
        // must still offer the diff — clean is a real surface, not a
        // disabled row (a clean entry opens the empty diff).
        engine.push_diff_frame(snapshot_list(vec![with_stats(
            diff_frame(
                "checkout-1",
                "/repo",
                "",
                Some("main"),
                Some(&"a".repeat(40)),
            ),
            FrameStats {
                files: 0,
                additions: 0,
                deletions: 0,
                truncated: false,
            },
        )]));
        pump(visual, &runtime);
        assert!(
            visual.debug_bounds("chat-controls-changes-open").is_some(),
            "clean still offers the (empty) diff"
        );
        assert!(
            visual
                .debug_bounds("chat-controls-changes-additions")
                .is_some()
                && visual
                    .debug_bounds("chat-controls-changes-deletions")
                    .is_some(),
            "a clean tree keeps both totals, at zero"
        );
        assert!(
            visual
                .debug_bounds("chat-controls-changes-truncated")
                .is_none()
        );
        assert_eq!(engine.subscribers(), 1, "only the summary watches");
        assert!(diff_surfaces(&shell, visual).is_empty(), "no tabs yet");

        // The clean click opens THE canonical working-tree tab.
        let open = visual
            .debug_bounds("chat-controls-changes-open")
            .expect("clean entry renders");
        visual.simulate_click(open.center(), Default::default());
        pump(visual, &runtime);
        let opened = diff_surfaces(&shell, visual);
        assert_eq!(opened.len(), 1, "one canonical tab opened");
        let working_tree = crate::changes::DiffScope::WorkingTree.label().into_owned();
        assert_eq!(
            opened[0].1, working_tree,
            "the tab is the working-tree scope"
        );
        shell.read_with(visual, |shell, cx| {
            let key = shell.panel_key(cx);
            let id = opened[0].0;
            assert_eq!(
                shell.worktree_diff_tabs.get(&key),
                Some(&id),
                "the clean click registers the canonical tab"
            );
            assert_eq!(
                shell.panels.get(&key).right_active,
                super::super::RightSurface::Diff(id),
                "the empty diff tab is active"
            );
        });
        assert_eq!(
            engine.subscribers(),
            1,
            "the summary yields while the right pane is open; the tab keeps the stream"
        );

        // Repeat clean clicks re-aim the same tab — reuse is not a
        // dirty-frame privilege. The open pane hides the entry, so each
        // repeat closes it and waits for the summary's next frame.
        let clean = snapshot_list(vec![with_stats(
            diff_frame(
                "checkout-1",
                "/repo",
                "",
                Some("main"),
                Some(&"a".repeat(40)),
            ),
            FrameStats {
                files: 0,
                additions: 0,
                deletions: 0,
                truncated: false,
            },
        )]);
        for _ in 0..2 {
            shell.update(visual, |shell, cx| {
                if shell.right_pane_open(cx) {
                    shell.toggle_right_pane(cx);
                }
            });
            pump(visual, &runtime);
            engine.push_diff_frame(clean.clone());
            pump(visual, &runtime);
            let open = visual
                .debug_bounds("chat-controls-changes-open")
                .expect("entry still renders");
            visual.simulate_click(open.center(), Default::default());
            pump(visual, &runtime);
        }
        let after = diff_surfaces(&shell, visual);
        assert_eq!(after.len(), 1, "clean clicks never stack tabs");
        assert_eq!(after[0].0, opened[0].0, "the same tab was re-aimed");
    }

    #[gpui::test]
    fn chat_controls_changes_non_git_shows_status_and_starts_no_watch(
        cx: &mut gpui::TestAppContext,
    ) {
        let _locale = crate::i18n::tests::locale_lock();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let engine = Arc::new(ChangesEngine::default());
        let (shell, state) = make_changes_shell(
            cx,
            vec![
                git_chat_row("chat-a", "plain-space", None, "/plain"),
                git_chat_row("chat-b", "repo-space", Some("checkout-b"), "/repo"),
            ],
            vec![
                space_row("plain-space", "/plain", false),
                space_row("repo-space", "/repo", true),
            ],
            true,
        );
        attach_changes_engine(&state, engine.clone(), &runtime, cx);
        let visual = mount(&shell, cx);
        pump(visual, &runtime);

        // chat-a lives in a non-Git space: a named status, no clickable
        // entry, no subscription, no diff tab.
        assert!(
            visual
                .debug_bounds("chat-controls-changes-section")
                .is_some()
        );
        assert!(
            visual
                .debug_bounds("chat-controls-changes-status")
                .is_some()
        );
        assert!(visual.debug_bounds("chat-controls-changes-open").is_none());
        assert!(
            visual
                .debug_bounds("chat-controls-changes-branch")
                .is_none()
        );
        assert!(
            !engine
                .recorded()
                .iter()
                .any(|(method, _)| method == methods::WATCH_CHECKOUT_DIFFS),
            "a non-Git chat never subscribes"
        );
        assert!(diff_surfaces(&shell, visual).is_empty());
        shell.read_with(visual, |shell, _| {
            assert!(shell.chat_controls_watch.is_none());
        });

        // Switch to the git chat: the (fresh) subscription resolves the
        // pushed snapshot by checkout, and branch + stats appear.
        state.update(visual, |state, cx| {
            state.select_chat(Some("chat-b".into()), cx)
        });
        pump(visual, &runtime);
        engine.push_diff_frame(snapshot_list(vec![diff_frame(
            "checkout-b",
            "/repo",
            "+x\n",
            Some("main"),
            Some(&"a".repeat(40)),
        )]));
        pump(visual, &runtime);
        assert!(visual.debug_bounds("chat-controls-changes-open").is_some());
        assert!(
            visual
                .debug_bounds("chat-controls-changes-branch")
                .is_some()
        );

        // Back to the non-Git chat: no residue — the previous chat's branch
        // and stats are gone and the subscription stopped.
        state.update(visual, |state, cx| {
            state.select_chat(Some("chat-a".into()), cx)
        });
        pump(visual, &runtime);
        assert!(
            visual
                .debug_bounds("chat-controls-changes-branch")
                .is_none()
        );
        assert!(visual.debug_bounds("chat-controls-changes-open").is_none());
        assert!(
            visual
                .debug_bounds("chat-controls-changes-status")
                .is_some()
        );
        shell.read_with(visual, |shell, _| {
            assert!(
                shell.chat_controls_changes.is_empty(),
                "no cross-chat frame residue"
            );
            assert!(shell.chat_controls_watch.is_none());
        });
        assert!(diff_surfaces(&shell, visual).is_empty());
    }

    #[gpui::test]
    fn chat_controls_changes_long_branch_name_stays_inside_the_panel(
        cx: &mut gpui::TestAppContext,
    ) {
        let _locale = crate::i18n::tests::locale_lock();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let engine = Arc::new(ChangesEngine::default());
        let (shell, state) = make_changes_shell(
            cx,
            vec![git_chat_row(
                "repo-chat",
                "repo-space",
                Some("checkout-1"),
                "/repo",
            )],
            vec![space_row("repo-space", "/repo", true)],
            true,
        );
        attach_changes_engine(&state, engine.clone(), &runtime, cx);
        let visual = mount(&shell, cx);
        pump(visual, &runtime);
        // A branch name far past any sane width (a long branch name must not
        // break the panel open).
        let long_branch = format!("feature/{}", "very-long-segment-".repeat(12));
        engine.push_diff_frame(snapshot_list(vec![diff_frame(
            "checkout-1",
            "/repo",
            "+x\n",
            Some(long_branch.as_str()),
            Some(&"a".repeat(40)),
        )]));
        pump(visual, &runtime);

        let panel = visual
            .debug_bounds("chat-controls-panel")
            .expect("panel renders");
        assert!(
            panel.size.width <= px(PANEL_WIDTH),
            "the panel stays at its max width: {:?}",
            panel.size.width
        );
        let branch = visual
            .debug_bounds("chat-controls-changes-branch")
            .expect("the branch row renders");
        assert!(
            branch.origin.x >= panel.origin.x
                && branch.origin.x + branch.size.width <= panel.origin.x + panel.size.width,
            "the branch row stays inside the panel (truncated, not overflowing): row {:?} panel {:?}",
            branch,
            panel
        );
        assert!(visual.debug_bounds("chat-controls-changes-open").is_some());
    }

    #[gpui::test]
    fn chat_controls_changes_unwatched_checkout_shows_unavailable_not_clean(
        cx: &mut gpui::TestAppContext,
    ) {
        let _locale = crate::i18n::tests::locale_lock();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let engine = Arc::new(ChangesEngine::default());
        let (shell, state) = make_changes_shell(
            cx,
            vec![git_chat_row(
                "gone-chat",
                "repo-space",
                Some("checkout-gone"),
                "/gone",
            )],
            vec![space_row("repo-space", "/gone", true)],
            true,
        );
        attach_changes_engine(&state, engine.clone(), &runtime, cx);
        let visual = mount(&shell, cx);

        // Loading: subscribed, the opening snapshot has not landed yet. No
        // clickable entry and no diff tab — a click now must not be able to
        // create a forever-Preparing tab.
        pump(visual, &runtime);
        assert_eq!(engine.subscribers(), 1, "the summary subscribed");
        assert!(
            visual
                .debug_bounds("chat-controls-changes-section")
                .is_some()
        );
        assert!(
            visual
                .debug_bounds("chat-controls-changes-status")
                .is_some()
        );
        assert!(visual.debug_bounds("chat-controls-changes-open").is_none());
        assert!(diff_surfaces(&shell, visual).is_empty());
        shell.read_with(visual, |shell, _| {
            assert!(!shell.chat_controls_snapshot_seen);
            assert!(shell.chat_controls_watch.is_some(), "subscribed");
        });

        // The snapshot arrives WITHOUT this checkout (the watcher skips
        // checkouts it cannot read): Unwatched — never clean.
        engine.push_diff_frame(snapshot_list(vec![diff_frame(
            "checkout-other",
            "/elsewhere",
            "+x\n",
            Some("main"),
            Some(&"a".repeat(40)),
        )]));
        pump(visual, &runtime);
        shell.read_with(visual, |shell, _| {
            assert!(shell.chat_controls_snapshot_seen, "snapshot processed");
            assert!(
                shell
                    .chat_controls_changes
                    .iter()
                    .all(|diff| diff.checkout_id != "checkout-gone"),
                "no frame for this chat's checkout — the snapshot skipped it"
            );
        });
        assert!(
            visual
                .debug_bounds("chat-controls-changes-status")
                .is_some()
        );
        assert!(
            visual.debug_bounds("chat-controls-changes-open").is_none(),
            "the unavailable folder renders no entry"
        );
        assert!(diff_surfaces(&shell, visual).is_empty());

        // A later frame for the checkout recovers the summary — Unwatched is
        // a state, not a deadlock.
        engine.push_diff_frame(diff_frame(
            "checkout-gone",
            "/gone",
            "+back\n",
            Some("main"),
            Some(&"a".repeat(40)),
        ));
        pump(visual, &runtime);
        assert!(visual.debug_bounds("chat-controls-changes-open").is_some());
        assert!(
            visual
                .debug_bounds("chat-controls-changes-branch")
                .is_some()
        );
    }

    /// A list frame folds nothing when it is empty — and that is exactly
    /// when the summary has to move: an EMPTY opening snapshot settles
    /// Loading into Unwatched, and an empty replace-all (the engine retiring
    /// a checkout that stopped being readable — `git_watch.rs`
    /// `resnapshot`) withdraws the last frame's statistics and entry. A
    /// re-render must never hang on the fold reporting a change.
    #[gpui::test]
    fn chat_controls_changes_an_empty_list_frame_still_rerenders(cx: &mut gpui::TestAppContext) {
        let _locale = crate::i18n::tests::locale_lock();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let engine = Arc::new(ChangesEngine::default());
        let (shell, state) = make_changes_shell(
            cx,
            vec![git_chat_row(
                "repo-chat",
                "repo-space",
                Some("checkout-1"),
                "/repo",
            )],
            vec![space_row("repo-space", "/repo", true)],
            true,
        );
        attach_changes_engine(&state, engine.clone(), &runtime, cx);
        let visual = mount(&shell, cx);
        pump(visual, &runtime);
        let notifies = std::rc::Rc::new(std::cell::Cell::new(0));
        let _subscription = visual.update(|_, cx| {
            cx.observe(&shell, {
                let notifies = notifies.clone();
                move |_, _| notifies.set(notifies.get() + 1)
            })
        });

        // An empty opening snapshot: nothing to fold, yet the summary has
        // left Loading for Unwatched — unavailable, so no clickable entry.
        let before = notifies.get();
        engine.push_diff_frame(snapshot_list(Vec::new()));
        pump(visual, &runtime);
        shell.read_with(visual, |shell, _| {
            assert!(shell.chat_controls_snapshot_seen)
        });
        assert!(
            notifies.get() > before,
            "the empty opening snapshot still re-renders the summary"
        );
        assert!(
            visual.debug_bounds("chat-controls-changes-open").is_none(),
            "an unavailable folder renders no entry"
        );

        // The checkout reads again and returns as a frame.
        engine.push_diff_frame(with_stats(
            diff_frame(
                "checkout-1",
                "/repo",
                "+added\n",
                Some("main"),
                Some(&"a".repeat(40)),
            ),
            FrameStats {
                files: 2,
                additions: 5,
                deletions: 3,
                truncated: false,
            },
        ));
        pump(visual, &runtime);
        assert!(visual.debug_bounds("chat-controls-changes-open").is_some());

        // Its retirement — the engine's replace-all list without it, empty
        // here — withdraws the statistics, the branch line and the entry.
        let before = notifies.get();
        engine.push_diff_frame(snapshot_list(Vec::new()));
        pump(visual, &runtime);
        assert!(notifies.get() > before, "the retirement re-renders");
        assert!(
            visual.debug_bounds("chat-controls-changes-open").is_none(),
            "the moved-away folder leaves no entry to open a diff from"
        );
        assert!(
            visual
                .debug_bounds("chat-controls-changes-branch")
                .is_none()
        );
        shell.read_with(visual, |shell, _| {
            assert!(
                shell.chat_controls_changes.is_empty(),
                "the stale frame is gone"
            );
        });
        assert!(diff_surfaces(&shell, visual).is_empty());
    }

    /// Closing the panel drops the summary's subscription at once: nothing
    /// has to arrive on the stream for the engine to see its subscriber go.
    /// The spawned watch is cancelled with its handle, which drops the
    /// stream and its subscriber guard — so an idle checkout costs nothing
    /// while the panel is closed.
    #[gpui::test]
    fn chat_controls_closing_the_panel_unsubscribes_without_waiting_for_a_frame(
        cx: &mut gpui::TestAppContext,
    ) {
        let _locale = crate::i18n::tests::locale_lock();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let engine = Arc::new(ChangesEngine::default());
        let (shell, state) = make_changes_shell(
            cx,
            vec![git_chat_row(
                "repo-chat",
                "repo-space",
                Some("checkout-1"),
                "/repo",
            )],
            vec![space_row("repo-space", "/repo", true)],
            true,
        );
        attach_changes_engine(&state, engine.clone(), &runtime, cx);
        let visual = mount(&shell, cx);
        pump(visual, &runtime);
        assert_eq!(engine.subscribers(), 1, "the summary subscribed");

        shell.update(visual, |shell, cx| {
            shell.set_chat_controls_expanded(false, cx)
        });
        // No frame is pushed: the pump only lets the in-memory server loop
        // (on the test's tokio runtime) see what the drop already sent.
        pump(visual, &runtime);
        assert!(
            visual.debug_bounds("chat-controls-panel").is_none(),
            "the panel closed"
        );
        assert_eq!(
            engine.subscribers(),
            0,
            "the subscription left with the panel — no frame needed"
        );

        // What the engine would push next reaches nothing: no task folds
        // frames for a closed panel.
        engine.push_diff_frame(diff_frame(
            "checkout-1",
            "/repo",
            "+late\n",
            Some("main"),
            Some(&"a".repeat(40)),
        ));
        pump(visual, &runtime);
        shell.read_with(visual, |shell, _| {
            assert!(shell.chat_controls_watch.is_none(), "no watch task");
            assert!(shell.chat_controls_changes.is_empty(), "nothing folded");
        });
    }

    /// The engine behind the five-section coexistence test: ONE client
    /// serving both standing watches — the Changes summary's diff stream and
    /// the attach-scoped background list — because a second attach would
    /// re-point every watch the state spawned. Every call is recorded before
    /// dispatch; everything beyond the two watches is UnknownMethod.
    #[derive(Default)]
    struct CoexistenceEngine {
        calls: Mutex<Vec<(String, serde_json::Value)>>,
        diff_txs: Mutex<Vec<mpsc::UnboundedSender<serde_json::Value>>>,
        bg_txs: Mutex<Vec<mpsc::UnboundedSender<serde_json::Value>>>,
    }

    impl CoexistenceEngine {
        /// Fan one diff frame out to every live diff subscriber.
        fn push_diff_frame(&self, value: serde_json::Value) {
            let txs = self.diff_txs.lock().expect("diff txs lock");
            for tx in txs.iter() {
                let _ = tx.unbounded_send(value.clone());
            }
        }

        /// Fan one background snapshot out to the standing watch.
        fn push_background_frame(&self, rows: Vec<serde_json::Value>) {
            let txs = self.bg_txs.lock().expect("background txs lock");
            for tx in txs.iter() {
                let _ = tx.unbounded_send(serde_json::Value::Array(rows.clone()));
            }
        }

        /// Live diff subscribers — a push is only deterministic once the
        /// subscription under test has registered.
        fn diff_subscribers(&self) -> usize {
            self.diff_txs.lock().expect("diff txs lock").len()
        }
    }

    #[async_trait::async_trait]
    impl holt_rpc::RpcService for CoexistenceEngine {
        async fn handle(
            &self,
            method: &str,
            params: serde_json::Value,
        ) -> Result<holt_rpc::RpcReply, holt_rpc::RpcError> {
            self.calls
                .lock()
                .expect("recorded RPC lock")
                .push((method.to_string(), params.clone()));
            match method {
                methods::WATCH_CHECKOUT_DIFFS => {
                    let (tx, rx) = mpsc::unbounded();
                    self.diff_txs.lock().expect("diff txs lock").push(tx);
                    Ok(holt_rpc::RpcReply::Stream(rx.boxed()))
                }
                methods::WATCH_BACKGROUND_PROCESSES => {
                    let (tx, rx) = mpsc::unbounded();
                    self.bg_txs.lock().expect("background txs lock").push(tx);
                    Ok(holt_rpc::RpcReply::Stream(rx.boxed()))
                }
                _ => Err(holt_rpc::RpcError::UnknownMethod(method.to_string())),
            }
        }
    }

    fn attach_coexistence_engine(
        state: &gpui::Entity<AppState>,
        engine: Arc<CoexistenceEngine>,
        runtime: &tokio::runtime::Runtime,
        cx: &mut gpui::TestAppContext,
    ) {
        let client = {
            let _guard = runtime.enter();
            holt_rpc::memory_client(engine)
        };
        state.update(cx, |state, cx| state.attach_test_engine(client, cx));
    }

    #[gpui::test]
    fn chat_controls_changes_named_states_leave_the_other_sections_intact(
        cx: &mut gpui::TestAppContext,
    ) {
        let _locale = crate::i18n::tests::locale_lock();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let engine = Arc::new(CoexistenceEngine::default());
        // Two chats over the same shared Todo transcript, both carrying an
        // active Mode and a Blocked Goal: chat-plain lives in a non-Git
        // space (NotGit), chat-unwatched is a git chat whose checkout the
        // snapshot never carries (Unwatched).
        let mut plain = git_chat_row("chat-plain", "plain-space", None, "/plain");
        plain.provider_mode = true;
        plain.goal = Some(goal(GoalStatus::Blocked, "coexist-goal"));
        let mut unwatched = git_chat_row(
            "chat-unwatched",
            "repo-space",
            Some("checkout-gone"),
            "/repo",
        );
        unwatched.provider_mode = true;
        unwatched.goal = Some(goal(GoalStatus::Blocked, "coexist-goal"));
        let (shell, state) = make_changes_shell(
            cx,
            vec![plain, unwatched],
            vec![
                space_row("plain-space", "/plain", false),
                space_row("repo-space", "/repo", true),
            ],
            true,
        );
        state.update(cx, |state, _| {
            state.transcript = todo_transcript(long_todos());
            set_phase(state, "coexist-goal", LoopPhase::Blocked);
        });
        attach_coexistence_engine(&state, engine.clone(), &runtime, cx);
        let visual = mount(&shell, cx);
        pump(visual, &runtime);
        engine.push_background_frame(vec![
            workflow_row("plain-run", "chat-plain", "plain sweep", 2, 500, 1_000),
            process_row(
                "plain-proc",
                "chat-plain",
                "sleep 30",
                Some(7),
                true,
                None,
                2_000,
            ),
        ]);
        pump(visual, &runtime);

        // NotGit: the named status co-renders with Mode / Goal / Todo /
        // Background, subscribes nothing, and creates no diff.
        assert!(
            visual
                .debug_bounds("chat-controls-changes-status")
                .is_some(),
            "the non-Git status line renders"
        );
        assert!(visual.debug_bounds("chat-controls-changes-open").is_none());
        assert_eq!(
            engine.diff_subscribers(),
            0,
            "a non-Git chat never subscribes the diff watch"
        );
        assert!(diff_surfaces(&shell, visual).is_empty(), "no diff tab");
        assert!(visual.debug_bounds("chat-controls-mode-section").is_some());
        assert!(visual.debug_bounds("chat-controls-goal-section").is_some());
        assert!(visual.debug_bounds("chat-controls-todo-section").is_some());
        assert!(
            visual
                .debug_bounds("chat-controls-background-section")
                .is_some()
        );
        for id in ["plain-run", "plain-proc"] {
            assert!(
                visual.debug_bounds(bg_selector("act", id)).is_some(),
                "background row {id} renders beside the non-Git status"
            );
        }

        // Switch to the git chat whose checkout the snapshot skips —
        // Unwatched — and the other sections keep rendering their content.
        // `select_chat` clears the transcript and the queue (they belong to
        // the chat we are leaving), so the fixture re-feeds both afterwards
        // to stand in for the new chat's replay.
        state.update(visual, |state, cx| {
            state.select_chat(Some("chat-unwatched".into()), cx);
            state.transcript = todo_transcript(long_todos());
            set_phase(state, "coexist-goal", LoopPhase::Blocked);
        });
        pump(visual, &runtime);
        assert_eq!(
            engine.diff_subscribers(),
            1,
            "the git chat's summary subscribed"
        );
        engine.push_background_frame(vec![workflow_row(
            "unwatched-run",
            "chat-unwatched",
            "unwatched sweep",
            1,
            250,
            3_000,
        )]);
        pump(visual, &runtime);
        assert!(
            visual
                .debug_bounds(bg_selector("act", "plain-run"))
                .is_none(),
            "the previous chat's rows do not survive the switch"
        );
        engine.push_diff_frame(snapshot_list(vec![diff_frame(
            "checkout-other",
            "/elsewhere",
            "+x\n",
            Some("main"),
            Some(&"a".repeat(40)),
        )]));
        pump(visual, &runtime);
        assert!(
            visual
                .debug_bounds("chat-controls-changes-status")
                .is_some(),
            "the unavailable status line renders"
        );
        assert!(
            visual.debug_bounds("chat-controls-changes-open").is_none(),
            "the unavailable folder renders no entry"
        );
        assert!(
            diff_surfaces(&shell, visual).is_empty(),
            "still no diff tab"
        );
        assert!(visual.debug_bounds("chat-controls-mode-section").is_some());
        assert!(visual.debug_bounds("chat-controls-goal-section").is_some());
        assert!(visual.debug_bounds("chat-controls-todo-section").is_some());
        assert!(
            visual
                .debug_bounds("chat-controls-background-section")
                .is_some()
        );
        assert!(
            visual
                .debug_bounds(bg_selector("act", "unwatched-run"))
                .is_some(),
            "the new chat's workflow row renders beside the unavailable status"
        );
    }

    #[gpui::test]
    fn chat_controls_changes_click_makes_no_model_request_new_turn_or_draft_change(
        cx: &mut gpui::TestAppContext,
    ) {
        let _locale = crate::i18n::tests::locale_lock();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let engine = Arc::new(ChangesEngine::default());
        let (shell, state) = make_changes_shell(
            cx,
            vec![git_chat_row(
                "repo-chat",
                "repo-space",
                Some("checkout-1"),
                "/repo",
            )],
            vec![space_row("repo-space", "/repo", true)],
            true,
        );
        attach_changes_engine(&state, engine.clone(), &runtime, cx);
        let visual = mount(&shell, cx);
        pump(visual, &runtime);
        engine.push_diff_frame(snapshot_list(vec![diff_frame(
            "checkout-1",
            "/repo",
            "+x\n",
            Some("main"),
            Some(&"a".repeat(40)),
        )]));
        pump(visual, &runtime);

        // Prefill the Composer draft, then forget everything the attach and
        // snapshot phases recorded: only the click's own traffic counts.
        const DRAFT: &str = "a draft the diff must not touch";
        shell.update(visual, |shell, cx| {
            shell
                .composer
                .update(cx, |composer, cx| composer.test_set_draft(DRAFT, cx));
        });
        pump(visual, &runtime);
        let draft_before =
            shell.read_with(visual, |shell, cx| shell.composer.read(cx).test_draft(cx));
        assert_eq!(draft_before, DRAFT);
        engine.clear_calls();

        let open = visual
            .debug_bounds("chat-controls-changes-open")
            .expect("dirty entry renders");
        visual.simulate_click(open.center(), Default::default());
        pump(visual, &runtime);

        // Every call the click produced is diff-streaming or branch listing —
        // the full record proved nothing else was even attempted.
        let whitelisted = [methods::WATCH_CHECKOUT_DIFFS, methods::LIST_BRANCHES];
        let calls = engine.recorded();
        assert!(!calls.is_empty(), "the canonical tab fetched its content");
        for (method, _) in &calls {
            assert!(
                whitelisted.contains(&method.as_str()),
                "non-whitelisted call after the click: {method}"
            );
        }
        shell.read_with(visual, |shell, cx| {
            // No model request queue, no review surface, no Turn.
            assert!(state.read(cx).message_queue.is_none());
            assert!(shell.turn_reviews.is_empty());
            // The click landed on the canonical working-tree diff.
            let active = shell.panels.get(&shell.panel_key(cx)).right_active;
            assert!(
                matches!(active, super::super::RightSurface::Diff(_)),
                "right_active is a diff tab: {active:?}"
            );
        });
        assert!(visual.debug_bounds("turn-review-content").is_none());
        let draft_after =
            shell.read_with(visual, |shell, cx| shell.composer.read(cx).test_draft(cx));
        assert_eq!(draft_after, DRAFT, "the Composer draft is byte-identical");
    }

    // ---- Background section ----

    /// One process row of a watch frame, mirroring the engine's wire shape
    /// (`kind: process` carries pid/exit fields).
    fn process_row(
        id: &str,
        chat: &str,
        command: &str,
        pid: Option<u32>,
        running: bool,
        exit: Option<i32>,
        started_at: u64,
    ) -> serde_json::Value {
        serde_json::json!({
            "processId": id,
            "chatId": chat,
            "command": command,
            "name": id,
            "cwd": "/repo",
            "pid": pid,
            "running": running,
            "startedAt": started_at,
            "exitCode": exit,
            "exitedAt": Option::<u64>::None,
            "kind": "process",
        })
    }

    /// One live workflow row (`processId` is the run's call id; no pid, no
    /// exit — it leaves the list when the run settles).
    fn workflow_row(
        id: &str,
        chat: &str,
        name: &str,
        agents: usize,
        tokens: u64,
        started_at: u64,
    ) -> serde_json::Value {
        serde_json::json!({
            "processId": id,
            "chatId": chat,
            "command": name,
            "cwd": "",
            "pid": null,
            "running": true,
            "startedAt": started_at,
            "exitCode": null,
            "exitedAt": null,
            "kind": "workflow",
            "agents": agents,
            "tokens": tokens,
        })
    }

    fn row_fixture(value: serde_json::Value) -> BackgroundProcessStatus {
        serde_json::from_value(value).expect("background row fixture")
    }

    /// `debug_bounds` only takes `&'static str`; the per-row selectors are
    /// built per test, so leak the few short strings.
    fn bg_selector(kind: &str, id: &str) -> &'static str {
        Box::leak(format!("chat-controls-bg-{kind}-{id}").into_boxed_str())
    }

    fn bg_state_mark(id: &str, shape: &str) -> &'static str {
        Box::leak(format!("chat-controls-bg-state-{id}-{shape}").into_boxed_str())
    }

    /// The engine behind the Background tests: EVERY incoming call is
    /// recorded before dispatch. `WATCH_BACKGROUND_PROCESSES` answers with a
    /// stream the test pushes the engine's snapshot frames into (the
    /// attach-scoped standing watch); the three row actions — kill, remove,
    /// stop-workflow — are recorded and answered `{}` (or a failure while
    /// [`BackgroundEngine::set_fail_actions`] is set, for the failure-path
    /// tests); everything else is UnknownMethod, so any accidental extra
    /// request shows up both in `recorded()` and as retry noise.
    #[derive(Default)]
    struct BackgroundEngine {
        calls: Mutex<Vec<(String, serde_json::Value)>>,
        watch_txs: Mutex<Vec<mpsc::UnboundedSender<serde_json::Value>>>,
        /// Live `SubscribeBackgroundProcess` streams. The sender keeps the
        /// stream open; the token dies with the client's side, so a dropped
        /// log view stops counting.
        log_streams: Mutex<
            Vec<(
                mpsc::UnboundedSender<serde_json::Value>,
                std::sync::Weak<()>,
            )>,
        >,
        fail_actions: Mutex<bool>,
        failed_calls: Mutex<Vec<String>>,
    }

    impl BackgroundEngine {
        /// Fan one snapshot frame out to every live watch subscriber.
        fn push_background_frame(&self, rows: Vec<serde_json::Value>) {
            let txs = self.watch_txs.lock().expect("watch txs lock");
            for tx in txs.iter() {
                let _ = tx.unbounded_send(serde_json::Value::Array(rows.clone()));
            }
        }

        fn recorded(&self) -> Vec<(String, serde_json::Value)> {
            self.calls.lock().expect("recorded RPC lock").clone()
        }

        fn clear_calls(&self) {
            self.calls.lock().expect("recorded RPC lock").clear();
        }

        /// Live `WatchBackgroundProcesses` subscribers — a push is only
        /// deterministic once the standing watch has registered.
        fn subscribers(&self) -> usize {
            self.watch_txs.lock().expect("watch txs lock").len()
        }

        /// Live process-log streams. Weak tokens from dropped subscriptions
        /// are dropped here, so the count is what's still held.
        fn log_subscribers(&self) -> usize {
            let mut streams = self.log_streams.lock().expect("log streams lock");
            streams.retain(|(_, token)| token.strong_count() > 0);
            streams.len()
        }

        /// Make the row-action methods fail (as an unreachable engine would)
        /// until cleared — the failure branch's test seam.
        fn set_fail_actions(&self, fail: bool) {
            *self.fail_actions.lock().expect("fail flag lock") = fail;
        }

        /// The methods the engine actually answered with an error, in order —
        /// proof the failure seam was live when the UI under test acted.
        fn failed(&self) -> Vec<String> {
            self.failed_calls.lock().expect("failed calls lock").clone()
        }

        /// The business actions only (kill / remove / stop-workflow) —
        /// watches and unrelated methods excluded.
        fn actions(&self) -> Vec<(String, serde_json::Value)> {
            self.recorded()
                .into_iter()
                .filter(|(method, _)| {
                    [
                        methods::KILL_BACKGROUND_PROCESS,
                        methods::REMOVE_BACKGROUND_PROCESS,
                        methods::STOP_WORKFLOW,
                    ]
                    .contains(&method.as_str())
                })
                .collect()
        }
    }

    #[async_trait::async_trait]
    impl holt_rpc::RpcService for BackgroundEngine {
        async fn handle(
            &self,
            method: &str,
            params: serde_json::Value,
        ) -> Result<holt_rpc::RpcReply, holt_rpc::RpcError> {
            self.calls
                .lock()
                .expect("recorded RPC lock")
                .push((method.to_string(), params.clone()));
            match method {
                methods::WATCH_BACKGROUND_PROCESSES => {
                    let (tx, rx) = mpsc::unbounded();
                    self.watch_txs.lock().expect("watch txs lock").push(tx);
                    Ok(holt_rpc::RpcReply::Stream(rx.boxed()))
                }
                methods::SUBSCRIBE_BACKGROUND_PROCESS => {
                    let (tx, rx) = mpsc::unbounded();
                    let token = std::sync::Arc::new(());
                    self.log_streams
                        .lock()
                        .expect("log streams lock")
                        .push((tx, std::sync::Arc::downgrade(&token)));
                    // The token stays alive for as long as the client holds
                    // the stream. The stored sender keeps it from ending.
                    Ok(holt_rpc::RpcReply::Stream(
                        rx.boxed()
                            .map(move |value| {
                                let _token = &token;
                                value
                            })
                            .boxed(),
                    ))
                }
                methods::KILL_BACKGROUND_PROCESS
                | methods::REMOVE_BACKGROUND_PROCESS
                | methods::STOP_WORKFLOW => {
                    if *self.fail_actions.lock().expect("fail flag lock") {
                        self.failed_calls
                            .lock()
                            .expect("failed calls lock")
                            .push(method.to_string());
                        Err(holt_rpc::RpcError::Failed(format!("{method} failed")))
                    } else {
                        holt_rpc::RpcReply::value(&serde_json::json!({}))
                    }
                }
                _ => Err(holt_rpc::RpcError::UnknownMethod(method.to_string())),
            }
        }
    }

    fn attach_background_engine(
        state: &gpui::Entity<AppState>,
        engine: Arc<BackgroundEngine>,
        runtime: &tokio::runtime::Runtime,
        cx: &mut gpui::TestAppContext,
    ) {
        let client = {
            let _guard = runtime.enter();
            holt_rpc::memory_client(engine)
        };
        state.update(cx, |state, cx| state.attach_test_engine(client, cx));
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

    /// The Goal Resume arm's window, as the tests hand it to `armed_for`.
    const ARM: Duration = Duration::from_millis(Shell::GOAL_RESUME_ARM_MS);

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
    fn chat_controls_background_arm_never_crosses_chats_or_dead_rows(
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

    #[gpui::test]
    fn chat_controls_background_close_panel_keeps_work_watch_and_rows(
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
            ("shell.rs", include_str!("../shell.rs")),
            ("tabs.rs", include_str!("tabs.rs")),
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
    fn chat_controls_background_chat_switch_shows_only_new_chat_rows(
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

    // ---- Task-05 evidence: the paths no earlier test asserted directly ----

    /// Unmounting the view takes the summary's subscription with it: the
    /// watch task dies with the Shell, its receiver with it, and the server
    /// sees the cancel at once — no frame needed.
    #[gpui::test]
    fn chat_controls_unmounting_the_view_unsubscribes(cx: &mut gpui::TestAppContext) {
        let _locale = crate::i18n::tests::locale_lock();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let engine = Arc::new(ChangesEngine::default());
        let (shell, state) = make_changes_shell(
            cx,
            vec![git_chat_row(
                "repo-chat",
                "repo-space",
                Some("checkout-1"),
                "/repo",
            )],
            vec![space_row("repo-space", "/repo", true)],
            true,
        );
        attach_changes_engine(&state, engine.clone(), &runtime, cx);
        let visual = mount(&shell, cx);
        pump(visual, &runtime);
        assert_eq!(engine.subscribers(), 1, "the summary subscribed");

        // The test's handle was the last reference outside the view.
        drop(shell);
        visual.update(|window, _| window.remove_window());
        pump(visual, &runtime);

        assert_eq!(
            engine.subscribers(),
            0,
            "the view going took the subscription with it"
        );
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

    /// A capped patch frame — the 3 MiB the engine sends for a huge diff —
    /// folds and renders like any other: statistics and the truncated badge
    /// straight off the frame, the entry clickable, and the patch itself
    /// never parsed on the summary's side.
    #[gpui::test]
    fn chat_controls_changes_summary_renders_a_capped_patch_frame(cx: &mut gpui::TestAppContext) {
        let _locale = crate::i18n::tests::locale_lock();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let engine = Arc::new(ChangesEngine::default());
        let (shell, state) = make_changes_shell(
            cx,
            vec![git_chat_row(
                "repo-chat",
                "repo-space",
                Some("checkout-1"),
                "/repo",
            )],
            vec![space_row("repo-space", "/repo", true)],
            true,
        );
        attach_changes_engine(&state, engine.clone(), &runtime, cx);
        let visual = mount(&shell, cx);
        pump(visual, &runtime);

        // Past the engine's 3 MiB patch cap, as a cut hunk arrives.
        let capped = "+payload\n".repeat(400_000);
        assert!(capped.len() > 3 * 1024 * 1024);
        let bytes = capped.len();
        engine.clear_calls();
        engine.push_diff_frame(with_stats(
            diff_frame(
                "checkout-1",
                "/repo",
                &capped,
                Some("main"),
                Some(&"a".repeat(40)),
            ),
            FrameStats {
                files: 1,
                additions: 400_000,
                deletions: 0,
                truncated: true,
            },
        ));
        pump(visual, &runtime);

        assert!(
            visual
                .debug_bounds("chat-controls-changes-truncated")
                .is_some(),
            "the capped frame shows as truncated"
        );
        assert!(
            visual.debug_bounds("chat-controls-changes-open").is_some(),
            "and still opens the diff"
        );
        shell.read_with(visual, |shell, _| {
            let diff = shell.chat_controls_changes.first().expect("folded frame");
            assert_eq!(
                diff.patch.len(),
                bytes,
                "the patch rides the frame unparsed"
            );
            assert_eq!(diff.additions, 400_000);
            assert!(diff.truncated);
        });
        // Folding and rendering the capped frame sent the engine nothing.
        assert!(
            engine.recorded().is_empty(),
            "rendering a capped frame asks the engine for nothing: {:?}",
            engine.recorded()
        );
    }

    /// The right pane opening takes Chat Controls off the table: with the
    /// panel's preference open and the left sidebar out, the panel hides,
    /// the Titlebar icon that opens it goes with it, and the Changes
    /// summary's watch is gone on the engine's side. Closing the right pane
    /// brings both back — nothing under the panel, the chat keeping its
    /// minimum — and no step writes the open preference. The left sidebar
    /// stays out the whole time.
    #[gpui::test]
    fn chat_controls_yield_while_the_right_pane_is_open(cx: &mut gpui::TestAppContext) {
        let _locale = crate::i18n::tests::locale_lock();
        cx.update(|cx| {
            cx.set_global(Theme::default());
            crate::motion::set_reduced_motion(cx, true);
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let engine = Arc::new(ChangesEngine::default());
        let state = cx.new(|_| {
            let mut state = AppState::new();
            state.selected_chat = Some("wide".into());
            state.chats = vec![git_chat_row(
                "wide",
                "repo-space",
                Some("checkout-wide"),
                "/wide",
            )];
            state.spaces = vec![space_row("repo-space", "/wide", true)];
            state
        });
        attach_changes_engine(&state, engine.clone(), &runtime, cx);
        let (shell, visual) = cx.add_window_view(|_, cx| {
            let mut shell = Shell::new(
                state.clone(),
                crate::state::EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            );
            shell.debug_gate = Some(crate::state::GatePhase::Ready);
            shell.active_chat = "wide".into();
            shell.settings.sidebar_collapsed = false;
            shell.settings.state_card_expanded = true;
            shell
        });
        visual.simulate_resize(size(px(1_800.0), px(900.0)));
        visual.run_until_parked();

        fn width(bounds: gpui::Bounds<gpui::Pixels>) -> f32 {
            f32::from(bounds.size.width)
        }
        fn near(a: f32, b: f32) -> bool {
            (a - b).abs() < 0.5
        }
        fn content_and_column(
            visual: &mut gpui::VisualTestContext,
        ) -> (gpui::Bounds<gpui::Pixels>, gpui::Bounds<gpui::Pixels>) {
            (
                visual
                    .debug_bounds("conversation-content")
                    .expect("conversation content"),
                visual
                    .debug_bounds("chat-dropzone")
                    .expect("conversation column"),
            )
        }

        // Left list out, right pane closed: the icon and the panel both
        // show, and the summary's watch is the engine's one subscriber.
        visual.run_until_parked();
        pump(visual, &runtime);
        let sidebar = visual
            .debug_bounds("sidebar-new-chat")
            .expect("the chat list is out on the left");
        let (_, column) = content_and_column(visual);
        assert!(
            sidebar.right() <= column.left(),
            "the chat list stands beside the column: {sidebar:?} {column:?}"
        );
        assert_eq!(engine.subscribers(), 1, "the summary subscribed");
        assert!(visual.debug_bounds("chat-controls-trigger").is_some());
        assert!(
            visual.debug_bounds("chat-controls-panel").is_some(),
            "the panel shows with the left sidebar out"
        );

        // The right pane opens, by its own toggle: the icon and the panel
        // both leave, the content takes the column back, and the summary's
        // watch is gone on the engine's side.
        shell.update(visual, |shell, cx| shell.toggle_right_pane(cx));
        visual.run_until_parked();
        pump(visual, &runtime);
        let (content, column) = content_and_column(visual);
        assert!(
            visual.debug_bounds("chat-controls-trigger").is_none(),
            "no icon while the right pane is open"
        );
        assert!(visual.debug_bounds("chat-controls-panel").is_none());
        assert!(
            column.right() < px(1_799.0),
            "the docked pane keeps its share of the window: {column:?}"
        );
        assert!(
            near(width(content), width(column)),
            "the content owns the whole column again: {content:?} {column:?}"
        );
        assert_eq!(
            engine.subscribers(),
            0,
            "the summary's watch left with the panel"
        );
        shell.read_with(visual, |shell, cx| {
            assert!(shell.chat_controls_watch.is_none(), "no watch task");
            assert!(!shell.settings.sidebar_collapsed, "left sidebar still out");
            assert!(shell.right_pane_open(cx), "right pane out");
            assert!(!shell.right_pane_expanded, "not the takeover");
            assert!(
                shell.settings.state_card_expanded,
                "the avoidance never writes the preference"
            );
            assert!(!shell.chat_controls_panel_visible(shell.viewport_width, cx));
        });

        // Closing the right pane offers Chat Controls again.
        shell.update(visual, |shell, cx| shell.toggle_right_pane(cx));
        visual.run_until_parked();
        pump(visual, &runtime);
        let panel = visual
            .debug_bounds("chat-controls-panel")
            .expect("the panel returns once the right pane closes");
        let (content, column) = content_and_column(visual);
        assert!(visual.debug_bounds("chat-controls-trigger").is_some());
        assert!(
            content.right() <= panel.left(),
            "nothing lies under the panel"
        );
        assert!(
            panel.right() <= column.right(),
            "the panel stays inside the column: {panel:?} {column:?}"
        );
        assert!(
            content.size.width >= px(CHAT_PANEL_MIN),
            "the chat keeps its minimum: {:?}",
            content.size.width
        );
        assert_eq!(
            engine.subscribers(),
            1,
            "the summary re-arms once the panel shows again"
        );
        shell.read_with(visual, |shell, cx| {
            assert!(!shell.settings.sidebar_collapsed, "left sidebar still out");
            assert!(!shell.right_pane_open(cx), "right pane closed");
            assert!(shell.settings.state_card_expanded, "the preference stands");
            assert!(shell.chat_controls_panel_visible(shell.viewport_width, cx));
        });
    }

    /// Full Shell window with two chats and a background-process fake, the
    /// sidebar in and Chat Controls expanded, so a row click can open the
    /// right pane.
    fn with_process_log_window(
        cx: &mut gpui::TestAppContext,
        body: impl FnOnce(
            &gpui::Entity<Shell>,
            &gpui::Entity<AppState>,
            &Arc<BackgroundEngine>,
            &tokio::runtime::Runtime,
            &mut gpui::VisualTestContext,
        ),
    ) {
        let _locale = crate::i18n::tests::locale_lock();
        cx.update(|cx| {
            cx.set_global(Theme::default());
            crate::motion::set_reduced_motion(cx, true);
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let engine = Arc::new(BackgroundEngine::default());
        let state = cx.new(|_| {
            let mut state = AppState::new();
            state.selected_chat = Some("a".into());
            state.chats = vec![plain_chat("a"), plain_chat("b")];
            state
        });
        attach_background_engine(&state, engine.clone(), &runtime, cx);
        let (shell, visual) = cx.add_window_view(|_, cx| {
            let mut shell = Shell::new(
                state.clone(),
                crate::state::EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            );
            shell.debug_gate = Some(crate::state::GatePhase::Ready);
            shell.route = Route::Chat;
            shell.active_chat = "a".into();
            shell.settings.sidebar_collapsed = true;
            shell.settings.state_card_expanded = true;
            shell
        });
        visual.simulate_resize(size(px(1_800.0), px(900.0)));
        for _ in 0..20 {
            if engine.subscribers() >= 1 {
                break;
            }
            pump(visual, &runtime);
        }
        assert_eq!(engine.subscribers(), 1, "the standing watch subscribed");
        body(&shell, &state, &engine, &runtime, visual);
    }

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
                    matches!(
                        shell.resolved_right_active(cx),
                        super::super::RightSurface::ProcessLog(_)
                    ),
                    "the log tab is the active surface"
                );
                let title = shell
                    .right_surface_rows(cx)
                    .into_iter()
                    .find(|(surface, _)| {
                        matches!(surface, super::super::RightSurface::ProcessLog(_))
                    })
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
                            .filter(|surface| {
                                matches!(surface, super::super::RightSurface::ProcessLog(_))
                            })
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
                shell.close_right_surface(super::super::RightSurface::ProcessLog(id), window, cx);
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
                    !matches!(
                        shell.resolved_right_active(cx),
                        super::super::RightSurface::ProcessLog(_)
                    ),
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
                    tabs.iter().all(|surface| !matches!(
                        surface,
                        super::super::RightSurface::ProcessLog(_)
                    )),
                    "the log leaves the session that opened it"
                );
                assert!(
                    !matches!(
                        shell.panels.get("a").right_active,
                        super::super::RightSurface::ProcessLog(_)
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
                    shell.right_surface_rows(cx).iter().all(|(surface, _)| {
                        !matches!(surface, super::super::RightSurface::ProcessLog(_))
                    }),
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
                        .any(|(surface, _)| matches!(
                            surface,
                            super::super::RightSurface::ProcessLog(_)
                        )),
                    "switching back keeps the tab"
                );
                assert!(matches!(
                    shell.resolved_right_active(cx),
                    super::super::RightSurface::ProcessLog(_)
                ));
            });
        });
    }

    #[gpui::test]
    fn overflowing_todo_scrolls_only_its_list_while_changes_and_headers_stay_pinned(
        cx: &mut gpui::TestAppContext,
    ) {
        with_process_log_window(cx, |shell, state, engine, runtime, visual| {
            let todos: Vec<TodoCardItem> = (0..18)
                .map(|index| TodoCardItem {
                    title: format!("Task {index}: {}", "long description ".repeat(4)),
                    status: if index < 4 {
                        TodoItemStatus::Done
                    } else if index == 4 {
                        TodoItemStatus::InProgress
                    } else {
                        TodoItemStatus::Pending
                    },
                })
                .collect();
            state.update(visual, |state, cx| {
                state.transcript = todo_transcript(todos);
                cx.notify();
            });
            engine.push_background_frame(vec![
                process_row("p1", "a", "sleep 10", None, true, None, 1_000),
                process_row("p2", "a", "sleep 20", None, true, None, 2_000),
            ]);
            pump(visual, runtime);

            // Expand Todo so all 18 rows render and exceed the 480px panel cap.
            let toggle = visual
                .debug_bounds("chat-controls-todo-toggle")
                .expect("Show all toggle");
            visual.simulate_click(toggle.center(), Default::default());
            pump(visual, runtime);

            let body = visual
                .debug_bounds("chat-controls-body")
                .expect("panel body");
            assert!(
                body.size.height <= px(PANEL_MAX_BODY_HEIGHT + 0.5),
                "panel stays capped: {body:?}"
            );
            let changes_before = visual
                .debug_bounds("chat-controls-changes-section")
                .expect("changes section");
            let bg_list_before = visual
                .debug_bounds("chat-controls-bg-list")
                .expect("background list");
            assert!(
                bg_list_before.size.height >= px(2.0 * BG_ROW_HEIGHT + BG_ROW_GAP - 0.5),
                "small 2-row Background list stays unclipped: {bg_list_before:?}"
            );
            let progress_before = visual
                .debug_bounds("chat-controls-todo-progress")
                .expect("todo header progress");
            let toggle_before = visual
                .debug_bounds("chat-controls-todo-toggle")
                .expect("todo toggle");
            let todo_list = visual
                .debug_bounds("chat-controls-todo-list")
                .expect("todo list");
            let row0_before = visual
                .debug_bounds("chat-controls-todo-row-0")
                .expect("first todo row");

            visual.simulate_event(gpui::ScrollEvent {
                position: todo_list.center(),
                delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.0), px(-120.0))),
                ..Default::default()
            });
            visual.run_until_parked();

            let row0_after = visual
                .debug_bounds("chat-controls-todo-row-0")
                .expect("first todo row after scroll");
            assert!(
                row0_after.top() < row0_before.top(),
                "todo rows scrolled upward: before={row0_before:?} after={row0_after:?}"
            );
            let offset_y = shell.read_with(visual, |shell, _| {
                shell.chat_controls_todo_scroll.offset().y
            });
            assert!(offset_y < px(0.0), "todo scroll handle moved: {offset_y:?}");

            assert_eq!(
                visual.debug_bounds("chat-controls-changes-section"),
                Some(changes_before),
                "Changes stays pinned at the top"
            );
            assert_eq!(
                visual.debug_bounds("chat-controls-bg-list"),
                Some(bg_list_before),
                "Background stays pinned and unclipped"
            );
            assert_eq!(
                visual.debug_bounds("chat-controls-todo-progress"),
                Some(progress_before),
                "Todo header stays pinned"
            );
            assert_eq!(
                visual.debug_bounds("chat-controls-todo-toggle"),
                Some(toggle_before),
                "Show fewer toggle stays pinned"
            );
        });
    }

    #[gpui::test]
    fn overflowing_background_scrolls_only_its_list(cx: &mut gpui::TestAppContext) {
        with_process_log_window(cx, |shell, state, engine, runtime, visual| {
            let todos: Vec<TodoCardItem> = (0..2)
                .map(|index| TodoCardItem {
                    title: format!("Short task {index}"),
                    status: TodoItemStatus::Pending,
                })
                .collect();
            state.update(visual, |state, cx| {
                state.transcript = todo_transcript(todos);
                cx.notify();
            });
            let bg_rows: Vec<serde_json::Value> = (0..20)
                .map(|index| {
                    process_row(
                        &format!("p{index}"),
                        "a",
                        &format!("cmd {index}"),
                        None,
                        true,
                        None,
                        1_000 + index as u64,
                    )
                })
                .collect();
            engine.push_background_frame(bg_rows);
            pump(visual, runtime);

            let body = visual
                .debug_bounds("chat-controls-body")
                .expect("panel body");
            assert!(
                body.size.height <= px(PANEL_MAX_BODY_HEIGHT + 0.5),
                "panel stays capped: {body:?}"
            );
            let changes_before = visual
                .debug_bounds("chat-controls-changes-section")
                .expect("changes section");
            let todo_list_before = visual
                .debug_bounds("chat-controls-todo-list")
                .expect("todo list");
            assert!(
                todo_list_before.size.height >= px(2.0 * TODO_ROW_MIN_HEIGHT - 0.5),
                "small 2-row Todo list stays unclipped: {todo_list_before:?}"
            );
            let bg_list = visual
                .debug_bounds("chat-controls-bg-list")
                .expect("background list");
            let bg_row0_before = visual
                .debug_bounds("chat-controls-bg-row-p0")
                .expect("first background row");

            visual.simulate_event(gpui::ScrollEvent {
                position: bg_list.center(),
                delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.0), px(-120.0))),
                ..Default::default()
            });
            visual.run_until_parked();

            let bg_row0_after = visual
                .debug_bounds("chat-controls-bg-row-p0")
                .expect("first background row after scroll");
            assert!(
                bg_row0_after.top() < bg_row0_before.top(),
                "background rows scrolled upward: before={bg_row0_before:?} after={bg_row0_after:?}"
            );
            let offset_y =
                shell.read_with(visual, |shell, _| shell.chat_controls_bg_scroll.offset().y);
            assert!(
                offset_y < px(0.0),
                "background scroll handle moved: {offset_y:?}"
            );

            assert_eq!(
                visual.debug_bounds("chat-controls-changes-section"),
                Some(changes_before),
                "Changes stays pinned at the top"
            );
            assert_eq!(
                visual.debug_bounds("chat-controls-todo-list"),
                Some(todo_list_before),
                "Todo stays pinned and unclipped"
            );
        });
    }
}
