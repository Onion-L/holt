//! The chat's token numbers, as composer chrome: a radial ring beside the
//! branch chip whose arc is the window occupancy, and the card its click
//! pins above the composer — occupancy on top, the context breakdown as a
//! stacked bar and one row per category below.
//!
//! The card's rows and its View Report link open the right-pane report: the
//! latest request's full context (system prompt, rules, tools, skills, MCP
//! servers, the conversation grouped by turns), fed by the same frame's
//! context snapshot. The engine's `ChatUsage` frame is the only input: the headline
//! numbers — gross, per-kind sums, occupancy, per-entry estimates — are the
//! engine's, never recomputed here. The one re-derivation is the report's
//! rule rows: the frame carries the System Prompt as one entry, so each
//! rule section's share is re-estimated from that same text to split what
//! the engine reports whole.
//!
//! Where things live. `card.rs`: the composer ring, its card and the
//! occupancy formatting the summary and report share. `watch.rs`: the watch
//! that lands frames on the selected chat and the shared next-request preview.
//! `report.rs`: the report model and `build_report`, from rows to garden
//! stones. `view.rs`: the summary, the report rows, text selection and the
//! view one render pass reads. `garden.rs`: the stones' labels, tooltip and
//! hit testing, on the geometry in `voronoi.rs`. This file keeps the panel —
//! its state, caches and `Render` entry, which decides the narrow/wide tree
//! at 720px — and the stone palette the report and garden share.

mod card;
mod garden;
mod report;
mod view;
mod voronoi;
mod watch;

pub(crate) use card::{CARD_WIDTH, card_content, percent, ring};
use card::{Occupancy, cache_hit_rate, estimated_mark, occupancy_of, occupancy_ring};
use report::{GardenStone, ReportModel, ReportRow, stone_for_section};
use view::PanelView;
pub(crate) use watch::{request_context_preview, spawn_watch};

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;

use gpui::base::SelectableText;
use gpui::{
    AnyElement, Bounds, Context, Div, Entity, FocusHandle, Hsla, IntoElement, KeyDownEvent,
    MouseButton, MouseMoveEvent, PathBuilder, Render, ScrollHandle, SharedString, Subscription,
    Task, Window, canvas, container_query, div, hsla, point, prelude::*, px, size,
};

use crate::{
    i18n::t,
    motion,
    pickers::Pickers,
    state::{AppState, EngineHandle},
    theme::{AccentColor, Theme, mix},
    token_display::compact_tokens,
    watch_coordinator::WatchCoordinator,
};
use holt_proto::ChatUsage;
use holt_rpc::{RpcError, methods};

fn share_percent_label(tokens: u64, total: u64) -> String {
    if total == 0 {
        return "0%".to_string();
    }
    let pct = (tokens as f64 / total as f64) * 100.0;
    if pct < 0.1 {
        t!("conversation_transcript.usage.report.less_than_point_one_pct").into_owned()
    } else if pct < 1.0 {
        format!("{pct:.1}%")
    } else {
        format!("{}%", pct.round() as u64)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StoneGlyph {
    Solid,
    Half,
    Hollow,
    None,
}

/// Kanso's garden palette is built from the active theme's surface ladder and
/// text polarity, then tinted along the stone-family hues. That keeps the
/// earthy stone identity on Holt's curated themes while custom variants and
/// frosted (glass) treatments carry their own surface tone instead of a
/// hardcoded near-black/near-white plate.
#[derive(Clone, Debug, PartialEq)]
struct KansoPalette {
    frame_bg: Hsla,
    shell_fill: Hsla,
    shell_rim: Hsla,
    shell_dot: Hsla,
    files_fill: Hsla,
    files_rim: Hsla,
    files_dot: Hsla,
    dialogue_fill: Hsla,
    dialogue_rim: Hsla,
    dialogue_dot: Hsla,
    tools_fill: Hsla,
    tools_rim: Hsla,
    tools_dot: Hsla,
    mcp_fill: Hsla,
    mcp_rim: Hsla,
    mcp_dot: Hsla,
    sys_rules_fill: Hsla,
    sys_rules_rim: Hsla,
    sys_rules_dot: Hsla,
    rules_dot: Hsla,
    skills_dot: Hsla,
    free_fill: Hsla,
    free_rim: Hsla,
    free_ripple: Hsla,
    free_dot: Hsla,
    selected_rim: Hsla,
    hover_rim: Hsla,
    stone_title: Hsla,
    stone_tokens: Hsla,
    free_title: Hsla,
    free_tokens: Hsla,
    glyph_color: Hsla,
}

/// Blend `base` toward a hue while keeping the theme-derived lightness — the
/// stone fills stay anchored to the panel's own brightness in every theme.
fn stone_tint(base: Hsla, hue: f32, sat: f32, strength: f32) -> Hsla {
    let anchor = hsla(hue, sat, base.l, 1.0);
    let mut mixed = mix(
        Hsla {
            h: base.h,
            s: base.s,
            l: base.l,
            a: 1.0,
        },
        anchor,
        strength,
    );
    mixed.a = 1.0;
    mixed
}

impl KansoPalette {
    fn from_theme(theme: &Theme) -> Self {
        let dark = theme.appearance.is_dark();
        // Fills derive from opaque theme surfaces even on frosted themes so
        // stone labels keep deterministic contrast; the garden frame below
        // carries the translucent frost treatment.
        let base = if theme.is_glass() {
            theme.window_tone()
        } else {
            theme.bg
        };
        let frame_seed = if dark {
            mix(theme.bg, theme.surface, 0.55)
        } else {
            mix(theme.surface, theme.text, 0.025)
        };
        let frame_solid = stone_tint(frame_seed, 0.30, 0.08, 0.10);
        let frame_alpha = if theme.is_frost() {
            theme.card_glass_bg().a
        } else {
            1.0
        };
        let frame_bg = frame_solid.opacity(frame_alpha);

        let fill_base = if dark {
            mix(theme.surface_raised, base, 0.20)
        } else {
            mix(theme.surface_raised, theme.text, 0.08)
        };
        let fill = |hue: f32, sat_dark: f32, sat_light: f32| -> Hsla {
            stone_tint(
                fill_base,
                hue,
                if dark { sat_dark } else { sat_light },
                0.78,
            )
        };
        let dot = |hue: f32, sat: f32| -> Hsla {
            let anchor = if dark {
                hsla(hue, sat, 0.62, 1.0)
            } else {
                hsla(hue, (sat * 1.45).min(0.48), 0.39, 1.0)
            };
            let mut mixed = mix(
                anchor,
                Hsla {
                    h: theme.text.h,
                    s: theme.text.s,
                    l: theme.text.l,
                    a: 1.0,
                },
                if dark { 0.18 } else { 0.08 },
            );
            mixed.a = 1.0;
            mixed
        };
        let rim = |hue: f32, sat_dark: f32, sat_light: f32| -> Hsla {
            if dark {
                hsla(hue, sat_dark, 0.72, 0.26)
            } else {
                hsla(hue, sat_light, 0.38, 0.30)
            }
        };
        let free_solid = {
            let mut mixed = mix(frame_solid, theme.text, if dark { 0.025 } else { 0.04 });
            mixed.a = 1.0;
            mixed
        };
        let free_fill = if theme.is_frost() {
            free_solid.opacity(frame_alpha)
        } else {
            free_solid
        };
        let free_dot = mix(theme.text_muted, theme.text_faint, 0.5);
        let hover_rim = {
            let mut mixed = mix(theme.text, theme.accent, 0.35);
            mixed.a = if dark { 0.60 } else { 0.66 };
            mixed
        };
        Self {
            frame_bg,
            shell_fill: fill(0.35, 0.14, 0.20),
            shell_rim: rim(0.35, 0.14, 0.20),
            shell_dot: dot(0.35, 0.22),
            files_fill: fill(0.58, 0.12, 0.18),
            files_rim: rim(0.58, 0.12, 0.18),
            files_dot: dot(0.58, 0.16),
            dialogue_fill: fill(0.50, 0.15, 0.20),
            dialogue_rim: rim(0.50, 0.15, 0.20),
            dialogue_dot: dot(0.50, 0.20),
            tools_fill: fill(0.59, 0.24, 0.26),
            tools_rim: rim(0.59, 0.24, 0.26),
            tools_dot: dot(0.59, 0.32),
            mcp_fill: fill(0.11, 0.30, 0.36),
            mcp_rim: rim(0.11, 0.30, 0.36),
            mcp_dot: dot(0.11, 0.34),
            sys_rules_fill: fill(0.76, 0.15, 0.18),
            sys_rules_rim: rim(0.76, 0.15, 0.18),
            sys_rules_dot: dot(0.76, 0.20),
            rules_dot: dot(0.44, 0.22),
            skills_dot: dot(0.04, 0.26),
            free_fill,
            free_rim: theme.ink(0.12),
            free_ripple: theme.ink(0.075),
            free_dot,
            selected_rim: theme.text.opacity(if dark { 0.72 } else { 0.78 }),
            hover_rim,
            stone_title: theme.text,
            stone_tokens: theme.text.opacity(0.82),
            free_title: theme.text_muted,
            free_tokens: theme.text_muted,
            glyph_color: theme.text.opacity(if dark { 0.88 } else { 0.84 }),
        }
    }
}

#[derive(Clone)]
struct CachedVoronoi {
    width_bits: u32,
    height_bits: u32,
    weights_sig: Vec<(String, u32, bool)>,
    cells: Arc<Vec<voronoi::VoronoiCell>>,
}

struct CachedReport {
    snapshot: Arc<holt_proto::ChatContextSnapshot>,
    occupancy: Occupancy,
    palette: KansoPalette,
    locale: String,
    report: Arc<ReportModel>,
}

/// Repo and branch of the selected chat, plus the occupancy and cache hit the
/// summary prints. Kept off the snapshot so a report or a checkout change can
/// refresh the header without rebuilding the prompt text.
fn usage_facts(state: &AppState) -> (Occupancy, Option<f64>, String) {
    let chat = state.selected_chat_row();
    let location = checkout_label(
        chat.and_then(|chat| chat.cwd.as_deref()),
        chat.and_then(|chat| chat.branch.as_deref()),
    );
    let (occupancy, cache_hit) = state
        .chat_usage
        .as_ref()
        .map(|usage| (occupancy_of(usage), cache_hit_rate(usage)))
        .unwrap_or((
            Occupancy {
                tokens: 0,
                window: None,
                estimated: false,
            },
            None,
        ));
    (occupancy, cache_hit, location)
}

fn checkout_label(cwd: Option<&str>, branch: Option<&str>) -> String {
    let project = cwd
        .map(str::trim)
        .filter(|cwd| !cwd.is_empty())
        .map(|cwd| holt_proto::view::project_label(Some(cwd)));
    let branch = branch.map(str::trim).filter(|branch| !branch.is_empty());
    match (project, branch) {
        (Some(project), Some(branch)) => format!("{project} · {branch}"),
        (Some(project), None) => project,
        (None, Some(branch)) => branch.to_string(),
        (None, None) => t!("conversation_transcript.usage.report.no_repo").into_owned(),
    }
}

/// The right-pane report. It owns only view state; the engine snapshot stays
/// immutable between model requests, so streaming transcript notifications do
/// not re-render kilobytes of expanded prompt and tool text. Occupancy and
/// the checkout label are copied beside the snapshot because a provider
/// report or a branch change can move the summary without a new Context.
pub(crate) struct ContextUsagePanel {
    snapshot: Option<Arc<holt_proto::ChatContextSnapshot>>,
    occupancy: Occupancy,
    /// The chat's main-run cache hit rate, copied beside the occupancy —
    /// same frame, same refresh story.
    cache_hit: Option<f64>,
    /// `repo · branch` for the selected chat, or the localized empty label.
    location: String,
    chat_id: Option<String>,
    expanded: HashSet<String>,
    selected_stone: Option<String>,
    hovered_stone: Option<String>,
    hovered_row: Option<String>,
    hover_local: Option<(f32, f32)>,
    /// Section to scroll to on the next render (the usage popover's category
    /// rows target one); cleared once its index has been handed to the
    /// scroll handle. Resolution (expand/select) waits until the target exists
    /// in the report so an absent section never selects a nonexistent stone.
    pending_reveal: Option<String>,
    /// Row a stone click asked the list to scroll to on the next render.
    pending_scroll: Option<String>,
    /// Last built report plus the inputs it was built from. Hover/pointer
    /// repaints reuse it instead of re-parsing snapshots and cloning strings.
    report_cache: Option<CachedReport>,
    scroll: ScrollHandle,
    focus_handle: FocusHandle,
    voronoi_cache: Rc<RefCell<Option<CachedVoronoi>>>,
    garden_bounds: Rc<Cell<Bounds<gpui::Pixels>>>,
    _observe: Subscription,
}

impl ContextUsagePanel {
    pub(crate) fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let (chat_id, snapshot, occupancy, cache_hit, location) = {
            let state = state.read(cx);
            let (occupancy, cache_hit, location) = usage_facts(state);
            (
                state.selected_chat.clone(),
                state
                    .chat_usage
                    .as_ref()
                    .and_then(|usage| usage.context.clone()),
                occupancy,
                cache_hit,
                location,
            )
        };
        let observe = cx.observe(&state, |this, state, cx| {
            let state = state.read(cx);
            let chat_id = state.selected_chat.clone();
            let chat_changed = chat_id != this.chat_id;
            let next = state
                .chat_usage
                .as_ref()
                .and_then(|usage| usage.context.as_ref());
            // Deep equality, deliberately. Pointer identity was tried and
            // rejected: every frame decodes a fresh Arc, so identity marks
            // every booking frame as a change and rebuilds the whole report
            // while it is open; the lossy watch also makes identity-based
            // revision schemes unsound. The compare walks content only while
            // the report panel lives, and a frame's own decode already paid
            // the same walk.
            let snapshot_changed = next != this.snapshot.as_ref();
            let (occupancy, cache_hit, location) = usage_facts(state);
            let facts_changed = occupancy != this.occupancy
                || cache_hit != this.cache_hit
                || location != this.location;
            if chat_changed {
                this.chat_id = chat_id;
                this.expanded.clear();
                this.selected_stone = None;
                this.hovered_stone = None;
                this.hovered_row = None;
                this.hover_local = None;
                this.pending_reveal = None;
                this.pending_scroll = None;
                this.report_cache = None;
                this.scroll.set_offset(gpui::Point::default());
            }
            if snapshot_changed {
                this.snapshot = next.cloned();
            }
            if facts_changed {
                this.occupancy = occupancy;
                this.cache_hit = cache_hit;
                this.location = location;
            }
            if chat_changed || snapshot_changed || facts_changed {
                cx.notify();
            }
        });
        Self {
            snapshot,
            occupancy,
            cache_hit,
            location,
            chat_id,
            expanded: HashSet::new(),
            selected_stone: None,
            hovered_stone: None,
            hovered_row: None,
            hover_local: None,
            pending_reveal: None,
            pending_scroll: None,
            report_cache: None,
            scroll: ScrollHandle::new(),
            focus_handle: cx.focus_handle(),
            voronoi_cache: Rc::new(RefCell::new(None)),
            garden_bounds: Rc::new(Cell::new(Bounds::default())),
            _observe: observe,
        }
    }

    /// Reveal a report section for the usage popover's category rows: expand
    /// it and scroll it to the top of the viewport on the next render. A
    /// section the snapshot does not have yet (preview still loading) reveals
    /// once it arrives; selection/expansion against real report rows happens
    /// there too, so an absent section never selects a nonexistent stone.
    pub(crate) fn reveal_section(&mut self, section: &str, cx: &mut Context<Self>) {
        if section.is_empty() {
            return;
        }
        if section == "conversation" {
            self.expanded.insert("shell".into());
            self.expanded.insert("files".into());
            self.expanded.insert("dialogue".into());
        } else {
            self.expanded.insert(section.to_string());
        }
        self.pending_reveal = Some(section.to_string());
        cx.notify();
    }

    fn prune_stale_state(&mut self, report: &ReportModel) {
        if let Some(id) = self.selected_stone.as_deref()
            && (report.stone_by_id(id).is_none() || report.rows_for_stone(id).next().is_none())
        {
            self.selected_stone = None;
        }
        if let Some(id) = self.hovered_stone.as_deref()
            && report.stone_by_id(id).is_none()
        {
            self.hovered_stone = None;
            self.hover_local = None;
        }
        if let Some(id) = self.hovered_row.as_deref()
            && !report.has_expandable_id(id)
        {
            self.hovered_row = None;
        }
        if self.hovered_stone.is_none() {
            self.hover_local = None;
        }
        if let Some(target) = self.pending_scroll.as_deref()
            && !report.has_target(target)
        {
            self.pending_scroll = None;
        }
        let pending_reveal = self.pending_reveal.as_deref();
        self.expanded.retain(|id| {
            report.has_expandable_id(id)
                || pending_reveal == Some(id.as_str())
                || (pending_reveal == Some("conversation")
                    && matches!(id.as_str(), "shell" | "files" | "dialogue"))
        });
    }

    /// Resolve a queued section reveal once its target exists. Returns the
    /// target id to scroll to; absent targets stay queued without touching
    /// selection.
    fn apply_pending_reveal(&mut self, report: &ReportModel) -> Option<String> {
        let target = self.pending_reveal.clone()?;
        if !report.has_target(&target) {
            return None;
        }
        self.pending_reveal = None;
        let mut selected = None;
        if target == "conversation" {
            let session_rows: Vec<&ReportRow> = report
                .groups
                .iter()
                .filter(|group| group.id == "session")
                .flat_map(|group| group.rows.iter())
                .collect();
            for row in &session_rows {
                self.expanded.insert(row.id.clone());
            }
            let preferred = ["shell", "files", "dialogue"];
            for row in preferred
                .iter()
                .filter_map(|id| session_rows.iter().find(|row| row.id == *id))
                .chain(session_rows.iter())
            {
                if report.stone_by_id(&row.stone_id).is_some() {
                    selected = Some(row.stone_id.clone());
                    break;
                }
            }
        } else if let Some(row) = report.row_by_id(&target) {
            self.expanded.insert(row.id.clone());
            let stone_id = stone_for_section(&target, &row.stone_id);
            if report.stone_by_id(&stone_id).is_some() {
                selected = Some(stone_id);
            }
        }
        self.selected_stone = selected;
        Some(target)
    }
}

impl Render for ContextUsagePanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx).clone();
        let Some(snapshot) = self.snapshot.as_ref().cloned() else {
            return div()
                .id("context-usage-report")
                .debug_selector(|| "context-usage-report".into())
                .track_focus(&self.focus_handle)
                .size_full()
                .flex()
                .flex_col()
                .child(
                    div()
                        .id("context-usage-empty")
                        .debug_selector(|| "context-usage-empty".into())
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .p(px(24.0))
                        .text_center()
                        .child(
                            div()
                                .debug_selector(|| "context-usage-preparing".into())
                                .text_size(crate::typography::ui_rems(12.5))
                                .text_color(theme.text_muted)
                                .child(t!("conversation_transcript.usage.report.empty")),
                        ),
                );
        };

        let palette = KansoPalette::from_theme(&theme);
        let locale = rust_i18n::locale().to_string();
        let mut rebuilt = false;
        let report = match self.report_cache.as_ref() {
            Some(cache)
                if Arc::ptr_eq(&cache.snapshot, &snapshot)
                    && cache.occupancy == self.occupancy
                    && cache.palette == palette
                    && cache.locale == locale =>
            {
                Arc::clone(&cache.report)
            }
            _ => {
                rebuilt = true;
                let report = Arc::new(Self::build_report(&snapshot, &self.occupancy, &palette));
                self.report_cache = Some(CachedReport {
                    snapshot: Arc::clone(&snapshot),
                    occupancy: self.occupancy,
                    palette: palette.clone(),
                    locale,
                    report: Arc::clone(&report),
                });
                report
            }
        };
        if rebuilt {
            self.prune_stale_state(&report);
        }

        let reveal_scroll = self.apply_pending_reveal(&report);
        let click_scroll = self
            .pending_scroll
            .take()
            .filter(|target| report.has_target(target));
        let scroll_target = click_scroll.or(reveal_scroll);

        let panel = cx.entity();
        let view = PanelView {
            report: Arc::clone(&report),
            palette: palette.clone(),
            theme: theme.clone(),
            occupancy: self.occupancy,
            cache_hit: self.cache_hit,
            location: self.location.clone(),
            expanded: self.expanded.clone(),
            selected_stone: self.selected_stone.clone(),
            hovered_stone: self.hovered_stone.clone(),
            hovered_row: self.hovered_row.clone(),
            hover_local: self.hover_local,
            panel,
            focus_handle: self.focus_handle.clone(),
            voronoi_cache: Rc::clone(&self.voronoi_cache),
            garden_bounds: Rc::clone(&self.garden_bounds),
        };
        let scroll = self.scroll.clone();
        let border_color = theme.border;

        let body = container_query(move |panel_size, _, _| {
            let wide = f32::from(panel_size.width) >= 720.0;
            if let Some(target) = scroll_target.as_deref()
                && let Some(index) = view.report.scroll_index_for(target, wide)
            {
                scroll.scroll_to_top_of_item(index);
            }
            if wide {
                let summary = view.render_summary();
                let garden = view.render_garden(true);
                let mut order = 1u64;
                let mut right_items: Vec<AnyElement> = Vec::new();
                for (gi, group) in view.report.groups.iter().enumerate() {
                    right_items.push(
                        div()
                            .px(px(16.0))
                            .when(gi > 0, |el| el.pt(px(8.0)))
                            .child(view.render_group_header(group))
                            .into_any_element(),
                    );
                    for row in &group.rows {
                        right_items.push(
                            div()
                                .px(px(16.0))
                                .child(view.render_row(row, &mut order))
                                .into_any_element(),
                        );
                    }
                }
                div()
                    .size_full()
                    .flex()
                    .flex_row()
                    .child(
                        div()
                            .w(gpui::relative(0.49))
                            .h_full()
                            .min_h_0()
                            .overflow_hidden()
                            .border_r_1()
                            .border_color(border_color)
                            .flex()
                            .flex_col()
                            .child(summary)
                            .child(garden),
                    )
                    .child(
                        div()
                            .id("context-usage-scroll")
                            .debug_selector(|| "context-usage-scroll".into())
                            .w(gpui::relative(0.51))
                            .h_full()
                            .min_h_0()
                            .overflow_y_scroll()
                            .track_scroll(&scroll)
                            .occlude()
                            .pt(px(8.0))
                            .pb(px(18.0))
                            .flex()
                            .flex_col()
                            .children(right_items),
                    )
                    .into_any_element()
            } else {
                let summary = view.render_summary();
                let garden = view.render_garden(false);
                let mut order = 1u64;
                let mut items: Vec<AnyElement> =
                    vec![summary.into_any_element(), garden.into_any_element()];
                for (gi, group) in view.report.groups.iter().enumerate() {
                    items.push(
                        div()
                            .px(px(16.0))
                            .when(gi > 0, |el| el.pt(px(8.0)))
                            .child(view.render_group_header(group))
                            .into_any_element(),
                    );
                    for row in &group.rows {
                        items.push(
                            div()
                                .px(px(16.0))
                                .child(view.render_row(row, &mut order))
                                .into_any_element(),
                        );
                    }
                }
                div()
                    .id("context-usage-scroll")
                    .debug_selector(|| "context-usage-scroll".into())
                    .size_full()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&scroll)
                    .occlude()
                    .pb(px(18.0))
                    .flex()
                    .flex_col()
                    .children(items)
                    .into_any_element()
            }
        });

        div()
            .id("context-usage-report")
            .debug_selector(|| "context-usage-report".into())
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape"
                    && !event.keystroke.modifiers.control
                    && !event.keystroke.modifiers.alt
                    && !event.keystroke.modifiers.platform
                    && !event.keystroke.modifiers.shift
                    && this.selected_stone.is_some()
                {
                    this.selected_stone = None;
                    cx.notify();
                    cx.stop_propagation();
                }
            }))
            .size_full()
            .flex()
            .flex_col()
            .child(div().flex_1().min_h_0().w_full().child(body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) mod common;
    /// Panel tests against a mounted report: reveal and scroll targets, the
    /// garden hover, the narrow and wide trees, selection, pruning and the
    /// cross-zone copy and color checks.
    mod panel;

    #[test]
    fn kanso_palette_tracks_theme_and_keeps_text_contrast() {
        use crate::theme::{contrast_ratio, flatten};
        let themes = [
            Theme::dark(),
            Theme::light(),
            Theme::dark_with_accent(AccentColor::Pink),
            Theme::light_with_accent(AccentColor::Green),
        ];
        for theme in &themes {
            let palette = KansoPalette::from_theme(theme);
            let fills = [
                ("shell", palette.shell_fill, palette.shell_dot),
                ("files", palette.files_fill, palette.files_dot),
                ("dialogue", palette.dialogue_fill, palette.dialogue_dot),
                ("tools", palette.tools_fill, palette.tools_dot),
                ("mcp", palette.mcp_fill, palette.mcp_dot),
                ("sys_rules", palette.sys_rules_fill, palette.sys_rules_dot),
            ];
            for (name, fill, dot) in fills {
                let bg = flatten(fill, theme.bg);
                for (role, fg) in [
                    ("title", palette.stone_title),
                    ("tokens", palette.stone_tokens),
                ] {
                    let ratio = contrast_ratio(flatten(fg, bg), bg);
                    assert!(
                        ratio >= 4.5,
                        "{name} {role} contrast {ratio:.2} in {:?}",
                        theme.appearance
                    );
                }
                let dot_ratio = contrast_ratio(flatten(dot, bg), bg);
                assert!(
                    dot_ratio >= 3.0,
                    "{name} dot contrast {dot_ratio:.2} in {:?}",
                    theme.appearance
                );
            }
            let free_bg = flatten(palette.free_fill, theme.bg);
            for (role, fg) in [
                ("free title", palette.free_title),
                ("free tokens", palette.free_tokens),
            ] {
                let ratio = contrast_ratio(flatten(fg, free_bg), free_bg);
                assert!(
                    ratio >= 4.5,
                    "{role} contrast {ratio:.2} in {:?}",
                    theme.appearance
                );
            }
            let frame = flatten(palette.frame_bg, theme.bg);
            assert!(contrast_ratio(palette.selected_rim, frame) >= 1.5);
        }
        let dark = KansoPalette::from_theme(&Theme::dark());
        let light = KansoPalette::from_theme(&Theme::light());
        assert!(dark.frame_bg.l < light.frame_bg.l);
        let mut custom = Theme::dark();
        custom.bg = gpui::hsla(0.6, 0.2, 0.08, 1.0);
        custom.surface = gpui::hsla(0.6, 0.2, 0.12, 1.0);
        custom.surface_raised = gpui::hsla(0.6, 0.2, 0.16, 1.0);
        let custom_palette = KansoPalette::from_theme(&custom);
        assert_ne!(custom_palette.frame_bg, dark.frame_bg);
        assert_ne!(custom_palette.shell_fill, dark.shell_fill);
        let mut glass = Theme::dark();
        glass.surface_treatment = holt_theme::SurfaceTreatment::Frosted;
        let glass_palette = KansoPalette::from_theme(&glass);
        assert_eq!(glass_palette.frame_bg.a, glass.card_glass_bg().a);
        if glass.is_frost() && glass.card_glass_bg().a < 1.0 {
            assert!(glass_palette.frame_bg.a < 1.0);
        }
    }
}
