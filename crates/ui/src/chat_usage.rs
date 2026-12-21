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

mod voronoi;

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

/// Diameter of the ring, and of the square button that carries it — the
/// composer footer's chips are 20px tall, so the trigger matches the row.
const RING_DIAMETER: f32 = 14.0;
const RING_BUTTON: f32 = 20.0;
/// Stroke width of the ring, and the polyline resolution of its two arcs.
const RING_STROKE: f32 = 2.0;
const RING_SEGMENTS: f32 = 64.0;
/// Card width: one context-category row (dot, name, tokens) with air to
/// spare; the composer feeds the popover its pill width and falls back to
/// this until the first width pass.
pub(crate) const CARD_WIDTH: f32 = 340.0;

/// How full the window the chat runs next would be, plus where the number
/// came from — the ring's arc and the card's first section.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Occupancy {
    pub(crate) tokens: u64,
    /// `None` (or zero) is an unknown window: a custom model, or a model no
    /// catalog row covers. The ring then has no fraction to draw.
    pub(crate) window: Option<u64>,
    /// The number is the History estimate rather than a provider report.
    pub(crate) estimated: bool,
}

impl Occupancy {
    /// The filled fraction of the track — 0.0 when the window is unknown,
    /// since an unknown window has no occupancy to claim.
    fn fraction(&self) -> f32 {
        match self.window.filter(|window| *window > 0) {
            Some(window) => (self.tokens as f64 / window as f64).clamp(0.0, 1.0) as f32,
            None => 0.0,
        }
    }
}

/// The frame's occupancy, folded for the ring and the card's header — the
/// only arithmetic this module does; the tokens themselves are the
/// engine's.
pub(crate) fn occupancy_of(usage: &ChatUsage) -> Occupancy {
    Occupancy {
        tokens: usage.occupancy.tokens,
        window: usage.occupancy.context_window,
        estimated: usage.occupancy.estimated,
    }
}

/// A fraction as a percentage with one decimal, a trailing `.0` dropped —
/// the convention [`compact_tokens`] already follows, so a clean 4 reads
/// `4%`, never `4.0%`.
pub(crate) fn percent(fraction: f64) -> String {
    let value = format!("{:.1}", fraction * 100.0);
    format!("{}%", value.trim_end_matches(".0"))
}

/// Prefix marking an estimated occupancy count; measured provider reports print
/// bare.
fn estimated_mark(estimated: bool) -> &'static str {
    if estimated { "≈" } else { "" }
}

/// The chat's main-run cache hit rate: cache reads over prompt tokens
/// (`input + cacheRead` of the `turn` records — cache writes stay out of the
/// denominator, matching the device Usage page's metric; providers report
/// `input` cache-read-exclusive). `None` until a turn carried prompt tokens —
/// there is no rate to state.
pub(crate) fn cache_hit_rate(usage: &ChatUsage) -> Option<f64> {
    let turn = usage.by_kind.get("turn")?;
    let prompt = turn.input + turn.cache_read;
    (prompt > 0).then(|| turn.cache_read as f64 / prompt as f64)
}

/// The ring beside the branch chip. A click pins the card above the composer;
/// it is deliberately not a hover tooltip, so the report action and the
/// numbers remain reachable with the pointer. `open` comes from the caller:
/// the footer renders during a `Pickers` update, so reading that entity here
/// would be a re-entrant GPUI borrow and panic at startup.
pub(crate) fn ring(
    usage: Option<&ChatUsage>,
    open: bool,
    theme: &Theme,
    pickers: &Entity<Pickers>,
) -> Option<gpui::Stateful<Div>> {
    let occupancy = occupancy_of(usage?);
    let pressed = pickers.clone();
    let clicked = pickers.clone();
    Some(
        div()
            .id("chat-usage-ring")
            .debug_selector(|| "chat-usage-ring".into())
            .flex_none()
            .size(px(RING_BUTTON))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(6.0))
            .cursor_pointer()
            .bg(if open {
                theme.element_hover
            } else {
                motion::hover_blend(
                    "chat-usage-ring",
                    gpui::transparent_black(),
                    theme.element_hover,
                )
            })
            .on_hover(motion::hover_listener("chat-usage-ring"))
            .on_mouse_down(gpui::MouseButton::Left, move |_, _, cx| {
                pressed.update(cx, |this, _| this.note_context_usage_press())
            })
            .on_click(move |_, window, cx| {
                clicked.update(cx, |this, cx| this.toggle_context_usage(window, cx))
            })
            .child(occupancy_ring(occupancy.fraction(), theme)),
    )
}

/// The ring itself: a faint track plus the occupied arc growing clockwise
/// from 12 o'clock. gpui paths have no arc primitive, so both are stroked
/// polylines — the same technique as `loaders::upload_progress_ring`.
fn occupancy_ring(fraction: f32, theme: &Theme) -> AnyElement {
    let track = theme.ink(0.15);
    let arc = theme.accent;
    let ring = canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let center = bounds.center();
            let radius = RING_DIAMETER / 2.0 - RING_STROKE;
            let mut paint_arc = |sweep: f32, color: Hsla| {
                if sweep <= 0.0 {
                    return;
                }
                let steps = ((RING_SEGMENTS * sweep).ceil() as usize).max(2);
                let at = |i: usize| {
                    let theta = -std::f32::consts::FRAC_PI_2
                        + std::f32::consts::TAU * sweep * (i as f32 / steps as f32);
                    point(
                        center.x + px(radius * theta.cos()),
                        center.y + px(radius * theta.sin()),
                    )
                };
                let mut builder = PathBuilder::stroke(px(RING_STROKE));
                builder.move_to(at(0));
                for i in 1..=steps {
                    builder.line_to(at(i));
                }
                if let Ok(path) = builder.build() {
                    window.paint_path(path, color);
                }
            };
            paint_arc(1.0, track);
            let sweep = if fraction > 0.0 {
                fraction.clamp(0.025, 1.0)
            } else {
                0.0
            };
            paint_arc(sweep, arc);
        },
    )
    .absolute()
    .inset_0();
    div()
        .relative()
        .size(px(RING_DIAMETER))
        .child(ring)
        .into_any_element()
}

/// The popover's context breakdown: occupancy percentage and token ratio over
/// a multi-segment stacked bar, followed by one row per context category.
pub(crate) fn card_content(usage: &ChatUsage, theme: &Theme) -> Div {
    let occupancy = occupancy_of(usage);
    let categories = context_categories(usage, theme);
    let entries_total: u64 = categories.iter().map(|category| category.tokens).sum();
    let unreported = usage
        .context
        .is_some()
        .then(|| unreported_gap(occupancy.tokens, entries_total))
        .flatten();
    div()
        .debug_selector(|| "chat-usage-card".into())
        .flex()
        .flex_col()
        .gap(px(10.0))
        .text_size(crate::typography::ui_rems(12.0))
        .child(card_occupancy_header(
            &occupancy,
            cache_hit_rate(usage),
            theme,
        ))
        .child(context_stacked_bar(
            occupancy.fraction(),
            &categories,
            theme,
        ))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(7.0))
                .pt(px(2.0))
                .children(
                    categories
                        .iter()
                        .map(|category| category_row(category, theme)),
                )
                .children(unreported.map(|gap| {
                    div()
                        .px(px(6.0))
                        .pt(px(1.0))
                        .font_family(theme.font_mono.clone())
                        .text_size(crate::typography::ui_rems(10.5))
                        .text_color(theme.text_muted)
                        .child(t!(
                            "conversation_transcript.usage.report.unreported_gap_only",
                            gap = compact_tokens(gap)
                        ))
                })),
        )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExtractedRule {
    pub(crate) path: String,
    pub(crate) content: String,
    pub(crate) estimated_tokens: u64,
    pub(crate) is_user_rule: bool,
}

/// A rule is user-level when it is NOT on the project walk: every project
/// `AGENTS.md` sits on the ancestor chain of the chat's cwd, and personal
/// rules (`~/.claude/…`) do not. Both inputs are engine-side strings (the
/// walked rule paths and the chat's folder), so a remote engine's paths
/// classify correctly — the env-var sniff this replaces judged the UI
/// machine's `HOME` instead.
fn is_user_rule_path(path: &str, cwd: Option<&str>) -> bool {
    let Some(cwd) = cwd else {
        // No folder to walk against: keep the project grouping, matching
        // the walk-less chat the engine itself runs.
        return false;
    };
    let Some(rule_dir) = std::path::Path::new(path).parent() else {
        return true;
    };
    let mut dir = Some(std::path::Path::new(cwd));
    while let Some(current) = dir {
        if current == rule_dir {
            return false;
        }
        dir = current.parent();
    }
    true
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ContextCategoryShare {
    pub(crate) key: &'static str,
    pub(crate) label: String,
    pub(crate) tokens: u64,
    pub(crate) color: Hsla,
}

/// Semantic hue for each context category — shared by the card's stacked bar
/// and legend dots, the report's bar chart, and the report's section icons.
/// Conversation rides [`Theme::accent`] — the color picked in Appearance —
/// while the rest take fixed hues from [`AccentColor::primary`] and semantic
/// tokens so the categories stay distinct across light and dark appearances
/// without bypassing [`Theme`]. Two presets coincide with the category whose
/// hue is drawn from them — Holt with tools, Pink with mcp — an accepted trade
/// that `conversation_follows_the_selected_accent` pins.
pub(crate) fn category_color(key: &str, theme: &Theme) -> Hsla {
    match key {
        "system" => theme.text_muted,
        "tools" => AccentColor::Holt.primary(theme.appearance),
        "rules" => theme.success,
        "skills" => theme.warning,
        "mcp" => AccentColor::Pink.primary(theme.appearance),
        "conversation" => theme.accent,
        _ => theme.text_faint,
    }
}

pub(crate) fn context_categories(usage: &ChatUsage, theme: &Theme) -> Vec<ContextCategoryShare> {
    use holt_proto::ChatContextEntryKind as Kind;

    let mut system_tokens = 0u64;
    let mut tools_tokens = 0u64;
    let mut rules_tokens = 0u64;
    let mut skills_tokens = 0u64;
    let mut mcp_tokens = 0u64;
    let mut conversation_tokens = 0u64;

    if let Some(snapshot) = usage.context.as_ref() {
        for entry in &snapshot.entries {
            match entry.kind {
                Kind::SystemPrompt => {
                    system_tokens += entry.estimated_tokens;
                }
                Kind::ProjectInstructions => {
                    rules_tokens += entry.estimated_tokens;
                }
                Kind::ToolDefinitions | Kind::Tool => {
                    tools_tokens += entry.estimated_tokens;
                }
                Kind::Skills | Kind::Skill => {
                    skills_tokens += entry.estimated_tokens;
                }
                Kind::McpServer => {
                    // Loading states explain each tool row in the report;
                    // the summary keeps one MCP category with their sum.
                    for child in &entry.children {
                        mcp_tokens += child.estimated_tokens;
                    }
                }
                Kind::UserMessage | Kind::AssistantMessage | Kind::ToolResult => {
                    conversation_tokens += entry.estimated_tokens;
                }
                Kind::Unknown => {
                    // A newer engine's entry kind: count it as prompt-side
                    // chrome rather than dropping its tokens from the bar.
                    system_tokens += entry.estimated_tokens;
                }
            }
        }
    } else {
        conversation_tokens = usage.occupancy.tokens;
    }

    let mut categories = vec![
        ContextCategoryShare {
            key: "system",
            label: t!("conversation_transcript.usage.category.system_prompt").into_owned(),
            tokens: system_tokens,
            color: category_color("system", theme),
        },
        ContextCategoryShare {
            key: "tools",
            label: t!("conversation_transcript.usage.category.tool_definitions").into_owned(),
            tokens: tools_tokens,
            color: category_color("tools", theme),
        },
        ContextCategoryShare {
            key: "rules",
            label: t!("conversation_transcript.usage.category.rules").into_owned(),
            tokens: rules_tokens,
            color: category_color("rules", theme),
        },
        ContextCategoryShare {
            key: "skills",
            label: t!("conversation_transcript.usage.category.skills").into_owned(),
            tokens: skills_tokens,
            color: category_color("skills", theme),
        },
    ];
    categories.push(ContextCategoryShare {
        key: "mcp",
        label: t!("conversation_transcript.usage.category.mcp").into_owned(),
        tokens: mcp_tokens,
        color: category_color("mcp", theme),
    });
    categories.push(ContextCategoryShare {
        key: "conversation",
        label: t!("conversation_transcript.usage.category.conversation").into_owned(),
        tokens: conversation_tokens,
        color: category_color("conversation", theme),
    });
    categories
}

fn card_occupancy_header(occupancy: &Occupancy, cache_hit: Option<f64>, theme: &Theme) -> Div {
    let left = match occupancy.window.filter(|window| *window > 0) {
        Some(window) => {
            let pct = percent(occupancy.tokens as f64 / window as f64);
            t!("conversation_transcript.usage.full", percent = pct).into_owned()
        }
        None => t!("conversation_transcript.usage.window_unknown")
            .trim_start_matches("· ")
            .to_string(),
    };
    // The `≈` mark follows the frame's `estimated` flag exactly as the report
    // summary's does — a measured occupancy prints bare numbers.
    let mark = estimated_mark(occupancy.estimated);
    let tokens = match occupancy.window.filter(|window| *window > 0) {
        Some(window) => t!(
            "conversation_transcript.usage.tokens_of_window",
            tokens = format!("{mark}{}", compact_tokens(occupancy.tokens)),
            window = compact_tokens(window)
        )
        .into_owned(),
        None => t!(
            "conversation_transcript.usage.tokens_only",
            tokens = format!("{mark}{}", compact_tokens(occupancy.tokens))
        )
        .into_owned(),
    };
    // The cache hit rides the token line — same muted register, and the row
    // stays two elements. Hidden until a turn carried prompt tokens.
    let right = match cache_hit {
        Some(rate) => format!(
            "{tokens} · {}",
            t!(
                "conversation_transcript.usage.cache_hit",
                percent = percent(rate)
            )
        ),
        None => tokens,
    };
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(
            div()
                .flex_none()
                .text_color(theme.text_muted)
                .child(SharedString::from(left)),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_color(theme.text_muted)
                .child(SharedString::from(right)),
        )
}

/// Keeps the popover's `tools`/`mcp` swatches visually distinct from
/// `conversation` when the active theme accent coincides with their pinned
/// `category_color` preset (e.g. default Holt accent vs. `tools`).
fn card_display_color(category: &ContextCategoryShare, theme: &Theme) -> Hsla {
    if category.color == theme.accent {
        match category.key {
            "tools" => return stone_tint(category.color, 0.56, 0.55, 0.62),
            "mcp" => return stone_tint(category.color, 0.88, 0.55, 0.52),
            _ => {}
        }
    }
    category.color
}

fn context_stacked_bar(fraction: f32, categories: &[ContextCategoryShare], theme: &Theme) -> Div {
    let active: Vec<&ContextCategoryShare> = categories
        .iter()
        .filter(|category| category.tokens > 0)
        .collect();
    let total: u64 = active.iter().map(|category| category.tokens).sum();
    let last = active.len().saturating_sub(1);
    let mut fill = div()
        .debug_selector(|| "usage-context-fill".into())
        .h_full()
        .w(gpui::relative(fraction.clamp(0.0, 1.0)))
        .rounded(px(3.0))
        .overflow_hidden()
        .flex()
        .flex_row();
    if active.is_empty() || total == 0 {
        fill = fill.bg(theme.accent);
    } else {
        // A sliver of usage still shows its colour: a sub-pixel fraction
        // rounds away at the track's width.
        fill = fill.min_w(px(3.0));
        for (index, category) in active.iter().enumerate() {
            let key = category.key;
            let share = (category.tokens as f32 / total as f32).clamp(0.0, 1.0);
            let segment = div()
                .debug_selector(move || format!("usage-category-segment-{key}"))
                .h_full()
                .bg(card_display_color(category, theme));
            fill = fill.child(if index == last {
                segment.flex_1()
            } else {
                segment.w(gpui::relative(share))
            });
        }
    }
    div()
        .debug_selector(|| "usage-context-track".into())
        .h(px(8.0))
        .w_full()
        .rounded(px(4.0))
        .overflow_hidden()
        .bg(theme.ink(0.14))
        .child(fill)
}

/// The report section a category row reveals. The popover rows' keys map 1:1
/// to report section ids except MCP, whose per-server sections are
/// `mcp-{index}` — the MCP row reveals the first.
fn category_section(key: &str) -> &str {
    match key {
        "mcp" => "mcp-0",
        other => other,
    }
}

fn category_row(category: &ContextCategoryShare, theme: &Theme) -> gpui::Stateful<Div> {
    let key = category.key;
    let section = category_section(key);
    div()
        .id(SharedString::from(format!("usage-category-{key}")))
        .debug_selector(move || format!("usage-category-{key}"))
        .cursor_pointer()
        .rounded(px(4.0))
        .px(px(6.0))
        .py(px(3.0))
        .hover(|style| style.bg(theme.element_hover))
        .on_click(move |_, window, cx| {
            window.dispatch_action(
                Box::new(crate::shell::OpenContextUsageSection(section.into())),
                cx,
            );
        })
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .child(
            div()
                .flex_none()
                .size(px(11.0))
                .rounded(px(3.0))
                .bg(card_display_color(category, theme)),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_color(theme.text)
                .child(SharedString::from(category.label.clone())),
        )
        .child(div().flex_1())
        .child(
            div()
                .flex_none()
                .text_color(theme.text_muted)
                .child(SharedString::from(compact_tokens(category.tokens))),
        )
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

/// Returns the unaccounted token gap when headline occupancy noticeably
/// exceeds the itemized entry sum (`>= 100` tokens or `>= 1%` of occupancy).
fn unreported_gap(occupancy_tokens: u64, entries_total: u64) -> Option<u64> {
    let gap = occupancy_tokens.saturating_sub(entries_total);
    if gap == 0 {
        return None;
    }
    let ratio = gap as f64 / occupancy_tokens.max(1) as f64;
    (gap >= 100 || entries_total == 0 || ratio >= 0.01).then_some(gap)
}

fn summary_occupancy_parts(
    occupancy: &Occupancy,
    cache_hit: Option<f64>,
) -> (Option<String>, String, Option<String>) {
    let tokens = compact_tokens(occupancy.tokens);
    let mark = estimated_mark(occupancy.estimated);
    let (pct_prefix, base) = match occupancy.window.filter(|window| *window > 0) {
        Some(window) => {
            let fraction = occupancy.tokens as f64 / window as f64;
            let pct = if occupancy.tokens > 0 && fraction < 0.001 {
                t!("conversation_transcript.usage.report.less_than_point_one_pct").into_owned()
            } else {
                percent(fraction)
            };
            let left = format!("{mark}{pct}");
            let body = t!(
                "conversation_transcript.usage.report.occupancy_with_window",
                used = format!("{mark}{tokens}"),
                window = compact_tokens(window)
            )
            .into_owned();
            (Some(left), body)
        }
        None => (
            None,
            t!(
                "conversation_transcript.usage.tokens_only",
                tokens = format!("{mark}{tokens}")
            )
            .into_owned(),
        ),
    };
    let cache = cache_hit.map(|rate| {
        t!(
            "conversation_transcript.usage.report.cache_hit_label",
            cache = percent(rate)
        )
        .into_owned()
    });
    (pct_prefix, base, cache)
}

#[cfg(test)]
fn summary_occupancy_line(
    occupancy: &Occupancy,
    cache_hit: Option<f64>,
) -> (Option<String>, String) {
    let (pct_prefix, base, _) = summary_occupancy_parts(occupancy, cache_hit);
    let line = match cache_hit {
        Some(rate) => t!(
            "conversation_transcript.usage.report.occupancy_with_cache",
            occupancy = base,
            cache = percent(rate)
        )
        .into_owned(),
        None => base,
    };
    (pct_prefix, line)
}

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

/// Label geometry for a single stone, derived from the cell's inscribed
/// circle (`visual_center` / `inradius` / `safe_text_chord`) and checked
/// against the actual polygon chord at the text block's top and bottom.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LabelTier {
    Full,
    Compact,
    TokensOnly,
}

#[derive(Clone, Copy, Debug)]
struct StoneLabelLayout {
    tier: LabelTier,
    center_x: f32,
    box_width: f32,
    top: f32,
    glyph_center: Option<(f32, f32)>,
}

const HOVER_DIM_FILL_ALPHA: f32 = 0.60;
const HOVER_DIM_LABEL_ALPHA: f32 = 0.56;
const HOVER_MOVE_NOTIFY_PX: f32 = 4.0;
const LABEL_MAX_WIDTH: f32 = 140.0;
const LABEL_CHAMFER_MARGIN: f32 = 2.0;
const FULL_LABEL_MIN_INRADIUS: f32 = 36.0;
const GLYPH_MIN_INRADIUS: f32 = 48.0;
const COMPACT_LABEL_MIN_INRADIUS: f32 = 19.0;
const TOKENS_LABEL_MIN_INRADIUS: f32 = 12.0;
const FULL_LABEL_MIN_WIDTH: f32 = 44.0;
const COMPACT_LABEL_MIN_WIDTH: f32 = 32.0;
const TOKENS_LABEL_MIN_WIDTH: f32 = 22.0;

fn chord_half_width(poly: &[(f32, f32)], center_x: f32, y: f32) -> f32 {
    if poly.len() < 3 {
        return 0.0;
    }
    let mut min_x = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    for index in 0..poly.len() {
        let (x0, y0) = poly[index];
        let (x1, y1) = poly[(index + 1) % poly.len()];
        let crosses = (y0 <= y && y <= y1) || (y1 <= y && y <= y0);
        if !crosses {
            continue;
        }
        if (y1 - y0).abs() < 1e-5 {
            min_x = min_x.min(x0).min(x1);
            max_x = max_x.max(x0).max(x1);
        } else {
            let x = x0 + (x1 - x0) * (y - y0) / (y1 - y0);
            min_x = min_x.min(x);
            max_x = max_x.max(x);
        }
    }
    if !min_x.is_finite() || !max_x.is_finite() {
        return 0.0;
    }
    (center_x - min_x).min(max_x - center_x).max(0.0)
}

fn label_box_at(
    cell: &voronoi::VoronoiCell,
    center: (f32, f32),
    half_height: f32,
    min_width: f32,
) -> Option<(f32, f32, f32, f32)> {
    if !voronoi::point_in_polygon(center, &cell.polygon) {
        return None;
    }
    let top = center.1 - half_height;
    let bottom = center.1 + half_height;
    let safe_half = (cell.safe_text_chord * 0.5).max(0.0);
    let chord = chord_half_width(&cell.polygon, center.0, top).min(chord_half_width(
        &cell.polygon,
        center.0,
        bottom,
    ));
    let half = safe_half.min(chord) - LABEL_CHAMFER_MARGIN;
    if half <= 0.0 {
        return None;
    }
    let width = (half * 2.0).min(LABEL_MAX_WIDTH);
    if width < min_width {
        return None;
    }
    let left = center.0 - width / 2.0;
    let right = center.0 + width / 2.0;
    if ![(left, top), (right, top), (left, bottom), (right, bottom)]
        .into_iter()
        .all(|corner| voronoi::point_in_polygon(corner, &cell.polygon))
    {
        return None;
    }
    Some((center.0, center.1, top, width))
}

fn pick_label_box(
    cell: &voronoi::VoronoiCell,
    half_height: f32,
    min_width: f32,
) -> Option<(f32, f32, f32, f32)> {
    let vis = label_box_at(cell, cell.visual_center, half_height, min_width);
    let cen = label_box_at(cell, cell.centroid, half_height, min_width);
    match (cen, vis) {
        (Some(c), Some(v)) if c.3 >= v.3 * 0.80 => Some(c),
        (_, Some(v)) => Some(v),
        (Some(c), None) => Some(c),
        (None, None) => None,
    }
}

fn stone_label_layout(cell: &voronoi::VoronoiCell, glyph: StoneGlyph) -> Option<StoneLabelLayout> {
    if cell.polygon.len() < 3 || cell.inradius <= 0.0 || cell.safe_text_chord <= 0.0 {
        return None;
    }
    if cell.inradius >= FULL_LABEL_MIN_INRADIUS
        && let Some((cx, cy, top, width)) = pick_label_box(cell, 16.0, FULL_LABEL_MIN_WIDTH)
    {
        let gy = cy - 22.0;
        let glyph_center = (glyph != StoneGlyph::None
            && cell.inradius >= GLYPH_MIN_INRADIUS
            && voronoi::point_in_polygon((cx, gy), &cell.polygon)
            && voronoi::point_in_polygon((cx, gy - 4.0), &cell.polygon)
            && chord_half_width(&cell.polygon, cx, gy) >= 8.0)
            .then_some((cx, gy));
        return Some(StoneLabelLayout {
            tier: LabelTier::Full,
            center_x: cx,
            box_width: width,
            top,
            glyph_center,
        });
    }
    if cell.inradius >= COMPACT_LABEL_MIN_INRADIUS
        && let Some((cx, _, top, width)) = pick_label_box(cell, 14.0, COMPACT_LABEL_MIN_WIDTH)
    {
        return Some(StoneLabelLayout {
            tier: LabelTier::Compact,
            center_x: cx,
            box_width: width,
            top,
            glyph_center: None,
        });
    }
    if cell.inradius >= TOKENS_LABEL_MIN_INRADIUS
        && let Some((cx, _, top, width)) = pick_label_box(cell, 6.5, TOKENS_LABEL_MIN_WIDTH)
    {
        return Some(StoneLabelLayout {
            tier: LabelTier::TokensOnly,
            center_x: cx,
            box_width: width,
            top,
            glyph_center: None,
        });
    }
    None
}

/// Compact tooltip geometry inside the garden frame. Natural-width up to
/// `TOOLTIP_MAX_WIDTH`, placed smartly beside/above/below the cursor and
/// clamped to every panel edge.
const TOOLTIP_MAX_WIDTH: f32 = 210.0;
const TOOLTIP_HEIGHT: f32 = 52.0;
const TOOLTIP_MARGIN: f32 = 8.0;
const TOOLTIP_GAP: f32 = 12.0;

#[derive(Clone, Copy, Debug, PartialEq)]
struct TooltipPlacement {
    left: f32,
    right: f32,
    top: f32,
    width: f32,
    align_right: bool,
}

fn tooltip_placement(
    anchor: (f32, f32),
    panel_width: f32,
    panel_height: f32,
) -> Option<TooltipPlacement> {
    let available = (panel_width - TOOLTIP_MARGIN * 2.0).max(0.0);
    if available < 80.0 {
        return None;
    }
    let width = TOOLTIP_MAX_WIDTH.min(available);
    let preferred_left = anchor.0 + TOOLTIP_GAP;
    let flipped_left = anchor.0 - TOOLTIP_GAP - width;
    let (left, right, align_right) = if preferred_left + width <= panel_width - TOOLTIP_MARGIN {
        (
            preferred_left,
            panel_width - (preferred_left + width),
            false,
        )
    } else if flipped_left >= TOOLTIP_MARGIN {
        (flipped_left, panel_width - (anchor.0 - TOOLTIP_GAP), true)
    } else {
        let max_left = (panel_width - width - TOOLTIP_MARGIN).max(TOOLTIP_MARGIN);
        let left = preferred_left
            .min(flipped_left)
            .clamp(TOOLTIP_MARGIN, max_left);
        (left, panel_width - (left + width), false)
    };

    let above = anchor.1 - TOOLTIP_HEIGHT - 10.0;
    let below = anchor.1 + TOOLTIP_GAP;
    let raw_top = if above >= TOOLTIP_MARGIN {
        above
    } else {
        below
    };
    let top = if panel_height >= TOOLTIP_HEIGHT + TOOLTIP_MARGIN * 2.0 {
        raw_top.clamp(
            TOOLTIP_MARGIN,
            (panel_height - TOOLTIP_HEIGHT - TOOLTIP_MARGIN).max(TOOLTIP_MARGIN),
        )
    } else {
        raw_top.clamp(0.0, (panel_height - TOOLTIP_HEIGHT).max(0.0))
    };
    Some(TooltipPlacement {
        left,
        right,
        top,
        width,
        align_right,
    })
}

fn resolve_voronoi_cells(
    cache: &Rc<RefCell<Option<CachedVoronoi>>>,
    stones: &[GardenStone],
    width: f32,
    height: f32,
) -> Arc<Vec<voronoi::VoronoiCell>> {
    let weights_sig: Vec<(String, u32, bool)> = stones
        .iter()
        .map(|s| (s.id.clone(), s.visual_weight.to_bits(), s.is_free))
        .collect();
    let w_bits = width.to_bits();
    let h_bits = height.to_bits();
    if let Some(cached) = cache.borrow().as_ref()
        && cached.width_bits == w_bits
        && cached.height_bits == h_bits
        && cached.weights_sig == weights_sig
    {
        return Arc::clone(&cached.cells);
    }
    let inputs: Vec<voronoi::VoronoiInput> = stones
        .iter()
        .map(|s| voronoi::VoronoiInput {
            id: s.id.clone(),
            visual_weight: s.visual_weight,
            is_free: s.is_free,
        })
        .collect();
    let cells = Arc::new(voronoi::compute_weighted_voronoi(&inputs, width, height));
    *cache.borrow_mut() = Some(CachedVoronoi {
        width_bits: w_bits,
        height_bits: h_bits,
        weights_sig,
        cells: Arc::clone(&cells),
    });
    cells
}

fn stone_share_text(stone: &GardenStone, used_total: u64, window: Option<u64>) -> String {
    if stone.is_free {
        let free_pct = window
            .filter(|window| *window > 0)
            .map(|window| percent(stone.tokens as f64 / window as f64))
            .unwrap_or_else(|| "—".into());
        t!(
            "conversation_transcript.usage.report.stone_free_pct",
            percent = free_pct
        )
        .into_owned()
    } else {
        t!(
            "conversation_transcript.usage.report.stone_of_used",
            percent = share_percent_label(stone.tokens, used_total)
        )
        .into_owned()
    }
}

#[derive(Clone, Debug)]
struct GardenStone {
    id: String,
    title: String,
    short: String,
    tokens: u64,
    fill: Hsla,
    rim: Hsla,
    dot: Hsla,
    glyph: StoneGlyph,
    hint: String,
    is_free: bool,
    visual_weight: f32,
}

#[derive(Clone, Debug)]
struct ReportItem {
    id: String,
    title: String,
    badge: Option<(String, bool)>,
    estimated_tokens: u64,
    content: String,
    /// Nested rows shown when the item expands (a turn's messages). Leaves
    /// keep this empty and show `content` instead.
    children: Vec<ReportItem>,
}

#[derive(Clone, Debug)]
struct ReportRow {
    id: String,
    stone_id: String,
    icon: &'static str,
    color: Hsla,
    title: String,
    sub: Option<String>,
    estimated_tokens: u64,
    /// Verbatim body shown when the row is open (e.g. System prompt). Empty
    /// for rows whose detail lives in `children`.
    content: String,
    content_selector: Option<String>,
    children: Vec<ReportItem>,
}

#[derive(Clone, Debug)]
struct ReportGroup {
    id: &'static str,
    title: String,
    total_tokens: u64,
    rows: Vec<ReportRow>,
}

struct ReportModel {
    stones: Vec<GardenStone>,
    groups: Vec<ReportGroup>,
    entries_total: u64,
    free_tokens: Option<u64>,
    model_label: String,
    request_badge: String,
    loading_mcp_servers: Vec<String>,
}

impl ReportModel {
    fn row_by_id(&self, id: &str) -> Option<&ReportRow> {
        self.groups
            .iter()
            .flat_map(|group| group.rows.iter())
            .find(|row| row.id == id)
    }

    fn rows_for_stone<'a>(&'a self, stone_id: &'a str) -> impl Iterator<Item = &'a ReportRow> + 'a {
        self.groups
            .iter()
            .flat_map(|group| group.rows.iter())
            .filter(move |row| row.stone_id == stone_id)
    }

    fn stone_by_id(&self, stone_id: &str) -> Option<&GardenStone> {
        self.stones.iter().find(|stone| stone.id == stone_id)
    }

    fn has_target(&self, target: &str) -> bool {
        if target == "conversation" {
            return self.groups.iter().any(|group| group.id == "session");
        }
        self.row_by_id(target).is_some()
    }

    fn has_expandable_id(&self, id: &str) -> bool {
        fn item_contains(item: &ReportItem, id: &str) -> bool {
            item.id == id || item.children.iter().any(|child| item_contains(child, id))
        }
        self.groups
            .iter()
            .flat_map(|group| group.rows.iter())
            .any(|row| row.id == id || row.children.iter().any(|item| item_contains(item, id)))
    }

    /// Child index of the target inside the right-side (or full narrow) scroll
    /// container, where narrow mode prepends `summary` and `garden` before the
    /// group headers and rows.
    fn scroll_index_for(&self, target: &str, wide: bool) -> Option<usize> {
        let mut index = if wide { 0usize } else { 2usize };
        for group in &self.groups {
            if target == "conversation" && group.id == "session" {
                return Some(index);
            }
            index += 1; // group header
            for row in &group.rows {
                if row.id == target {
                    return Some(index);
                }
                index += 1;
            }
        }
        None
    }
}

fn stone_for_section(target: &str, row_stone: &str) -> String {
    match target {
        "tools" => "tools".into(),
        section if section.starts_with("mcp-") => "mcp".into(),
        "system" | "rules" | "skills" => "sys_rules".into(),
        _ => row_stone.to_string(),
    }
}

fn is_shell_tool_name(name: Option<&str>) -> bool {
    matches!(
        name,
        Some("bash" | "run_command" | "background_output" | "background_status")
    )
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

    fn entry_title(entry: &holt_proto::ChatContextEntry) -> String {
        use holt_proto::ChatContextEntryKind as Kind;
        let index = entry
            .id
            .strip_prefix("message-")
            .and_then(|index| index.parse::<usize>().ok())
            .map_or(0, |index| index + 1);
        match entry.kind {
            Kind::SystemPrompt => t!("conversation_transcript.usage.report.system_prompt").into(),
            Kind::ToolDefinitions => t!(
                "conversation_transcript.usage.report.tool_definitions",
                count = entry.children.len()
            )
            .into(),
            Kind::Tool => entry.name.clone().unwrap_or_default(),
            Kind::McpServer => match entry.name.as_deref() {
                Some(server) => t!(
                    "conversation_transcript.usage.report.mcp_server",
                    server = server
                )
                .into_owned(),
                None => t!("conversation_transcript.usage.category.mcp").into_owned(),
            },
            Kind::Skill => entry.name.clone().unwrap_or_default(),
            Kind::Skills => t!(
                "conversation_transcript.usage.report.skills",
                count = entry.children.len()
            )
            .into(),
            Kind::ProjectInstructions => entry
                .name
                .as_deref()
                .map(|path| {
                    path.split('/')
                        .next_back()
                        .unwrap_or("AGENTS.md")
                        .to_string()
                })
                .unwrap_or_else(|| {
                    t!("conversation_transcript.usage.report.project_instructions").into_owned()
                }),
            Kind::UserMessage => {
                t!("conversation_transcript.usage.report.user", index = index).into()
            }
            Kind::AssistantMessage => t!(
                "conversation_transcript.usage.report.assistant",
                index = index
            )
            .into(),
            Kind::ToolResult => {
                let label = t!(
                    "conversation_transcript.usage.report.tool_result",
                    index = index
                );
                entry.name.as_ref().map_or_else(
                    || label.clone().into_owned(),
                    |name| format!("{label} · {name}"),
                )
            }
            // A newer engine's entry kind: name it when the entry carries
            // one, otherwise fall back to the generic label — the row and its
            // tokens stay visible either way.
            Kind::Unknown => entry.name.clone().unwrap_or_else(|| {
                t!("conversation_transcript.usage.report.unknown_entry").into_owned()
            }),
        }
    }

    fn request_badge(snapshot: &holt_proto::ChatContextSnapshot) -> String {
        if snapshot.preview {
            t!("conversation_transcript.usage.report.next_badge").into_owned()
        } else {
            t!("conversation_transcript.usage.report.latest_badge").into_owned()
        }
    }

    fn build_report(
        snapshot: &holt_proto::ChatContextSnapshot,
        occupancy: &Occupancy,
        palette: &KansoPalette,
    ) -> ReportModel {
        use holt_proto::ChatContextEntryKind as Kind;

        let mut system_row: Option<ReportRow> = None;
        let mut tools_row: Option<ReportRow> = None;
        let mut skills_row: Option<ReportRow> = None;
        let mut mcp_rows: Vec<ReportRow> = Vec::new();
        let mut extracted_rules: Vec<ExtractedRule> = Vec::new();

        let mut shell_items: Vec<ReportItem> = Vec::new();
        let mut file_items: Vec<ReportItem> = Vec::new();
        let mut dialogue_messages: Vec<(bool, ReportItem)> = Vec::new();
        let mut mcp_server_count = 0usize;
        let mut mcp_loaded_total = 0usize;
        let mut mcp_tools_total = 0usize;
        let mut mcp_has_loading_state = false;
        let mut single_mcp_title: Option<String> = None;
        let mut skill_count = 0usize;

        for entry in &snapshot.entries {
            match entry.kind {
                Kind::SystemPrompt => {
                    system_row = Some(ReportRow {
                        id: entry.id.clone(),
                        stone_id: "sys_rules".into(),
                        icon: crate::icons::TUNING,
                        color: palette.sys_rules_dot,
                        title: t!("conversation_transcript.usage.report.system_prompt")
                            .into_owned(),
                        sub: None,
                        estimated_tokens: entry.estimated_tokens,
                        content: entry.content.clone(),
                        content_selector: Some(format!("context-content-{}", entry.id)),
                        children: Vec::new(),
                    });
                }
                Kind::ProjectInstructions => {
                    let path = entry.name.clone().unwrap_or_default();
                    let is_user = is_user_rule_path(&path, snapshot.cwd.as_deref());
                    extracted_rules.push(ExtractedRule {
                        is_user_rule: is_user,
                        path,
                        content: entry.content.clone(),
                        estimated_tokens: entry.estimated_tokens,
                    });
                }
                Kind::ToolDefinitions => {
                    let mut children: Vec<ReportItem> = entry
                        .children
                        .iter()
                        .map(|tool| ReportItem {
                            id: tool.id.clone(),
                            title: Self::entry_title(tool),
                            badge: None,
                            estimated_tokens: tool.estimated_tokens,
                            content: Self::format_tool_content(&tool.content),
                            children: Vec::new(),
                        })
                        .collect();
                    children.sort_by(|a, b| {
                        b.estimated_tokens
                            .cmp(&a.estimated_tokens)
                            .then_with(|| a.title.cmp(&b.title))
                    });
                    tools_row = Some(ReportRow {
                        id: entry.id.clone(),
                        stone_id: "tools".into(),
                        icon: crate::icons::WRENCH,
                        color: palette.tools_dot,
                        title: t!("conversation_transcript.usage.report.tool_definitions_label")
                            .into_owned(),
                        sub: Some(
                            if entry.children.len() == 1 {
                                t!(
                                    "conversation_transcript.usage.report.tools_count.one",
                                    count = entry.children.len()
                                )
                            } else {
                                t!(
                                    "conversation_transcript.usage.report.tools_count.other",
                                    count = entry.children.len()
                                )
                            }
                            .into_owned(),
                        ),
                        estimated_tokens: entry.estimated_tokens,
                        content: String::new(),
                        content_selector: None,
                        children,
                    });
                }
                Kind::Skills => {
                    let mut children: Vec<ReportItem> = entry
                        .children
                        .iter()
                        .map(|skill| ReportItem {
                            id: skill.id.clone(),
                            title: Self::entry_title(skill),
                            badge: None,
                            estimated_tokens: skill.estimated_tokens,
                            content: skill.content.clone(),
                            children: Vec::new(),
                        })
                        .collect();
                    children.sort_by(|a, b| {
                        b.estimated_tokens
                            .cmp(&a.estimated_tokens)
                            .then_with(|| a.title.cmp(&b.title))
                    });
                    skill_count = entry.children.len();
                    skills_row = Some(ReportRow {
                        id: entry.id.clone(),
                        stone_id: "sys_rules".into(),
                        icon: crate::icons::CUBE,
                        color: palette.skills_dot,
                        title: t!("conversation_transcript.usage.report.skills_label").into_owned(),
                        sub: Some(
                            if skill_count == 1 {
                                t!(
                                    "conversation_transcript.usage.report.skills_count.one",
                                    count = skill_count
                                )
                            } else {
                                t!(
                                    "conversation_transcript.usage.report.skills_count.other",
                                    count = skill_count
                                )
                            }
                            .into_owned(),
                        ),
                        estimated_tokens: entry.estimated_tokens,
                        content: String::new(),
                        content_selector: None,
                        children,
                    });
                }
                Kind::McpServer => {
                    let server_prefix =
                        entry.name.as_ref().map(|server| format!("mcp__{server}__"));
                    let mut loaded_count = 0usize;
                    let mut has_loading_state = false;
                    let mut children: Vec<ReportItem> = entry
                        .children
                        .iter()
                        .map(|tool| {
                            let raw_title = Self::entry_title(tool);
                            let clean_title = server_prefix
                                .as_deref()
                                .and_then(|prefix| raw_title.strip_prefix(prefix))
                                .unwrap_or(&raw_title)
                                .to_string();
                            let badge = match tool.tool_loading_state {
                                Some(holt_proto::ToolLoadingState::Loaded) => {
                                    has_loading_state = true;
                                    loaded_count += 1;
                                    Some((
                                        t!("conversation_transcript.usage.report.tool_loaded")
                                            .into_owned(),
                                        true,
                                    ))
                                }
                                Some(holt_proto::ToolLoadingState::Deferred) => {
                                    has_loading_state = true;
                                    Some((
                                        t!("conversation_transcript.usage.report.tool_deferred")
                                            .into_owned(),
                                        false,
                                    ))
                                }
                                _ => None,
                            };
                            ReportItem {
                                id: tool.id.clone(),
                                title: clean_title,
                                badge,
                                estimated_tokens: tool.estimated_tokens,
                                content: Self::format_tool_content(&tool.content),
                                children: Vec::new(),
                            }
                        })
                        .collect();
                    children.sort_by(|a, b| {
                        b.estimated_tokens
                            .cmp(&a.estimated_tokens)
                            .then_with(|| a.title.cmp(&b.title))
                    });
                    let total = entry.children.len();
                    let title = Self::entry_title(entry);
                    mcp_server_count += 1;
                    mcp_loaded_total += loaded_count;
                    mcp_tools_total += total;
                    mcp_has_loading_state |= has_loading_state;
                    if mcp_server_count == 1 {
                        single_mcp_title = Some(title.clone());
                    }
                    let sub = if has_loading_state {
                        t!(
                            "conversation_transcript.usage.report.mcp_loaded_ratio",
                            loaded = loaded_count,
                            total = total
                        )
                        .into_owned()
                    } else if total == 1 {
                        t!(
                            "conversation_transcript.usage.report.mcp_tools_count.one",
                            count = total
                        )
                        .into_owned()
                    } else {
                        t!(
                            "conversation_transcript.usage.report.mcp_tools_count.other",
                            count = total
                        )
                        .into_owned()
                    };
                    mcp_rows.push(ReportRow {
                        id: entry.id.clone(),
                        stone_id: "mcp".into(),
                        icon: crate::icons::WIDGET,
                        color: palette.mcp_dot,
                        title,
                        sub: Some(sub),
                        estimated_tokens: entry.estimated_tokens,
                        content: String::new(),
                        content_selector: None,
                        children,
                    });
                }
                Kind::ToolResult => {
                    let item = ReportItem {
                        id: entry.id.clone(),
                        title: Self::entry_title(entry),
                        badge: entry.name.clone().map(|n| (n, false)),
                        estimated_tokens: entry.estimated_tokens,
                        content: entry.content.clone(),
                        children: Vec::new(),
                    };
                    if is_shell_tool_name(entry.name.as_deref()) {
                        shell_items.push(item);
                    } else {
                        file_items.push(item);
                    }
                }
                Kind::UserMessage | Kind::AssistantMessage | Kind::Unknown => {
                    dialogue_messages.push((
                        entry.kind == Kind::UserMessage,
                        ReportItem {
                            id: entry.id.clone(),
                            title: Self::entry_title(entry),
                            badge: None,
                            estimated_tokens: entry.estimated_tokens,
                            content: entry.content.clone(),
                            children: Vec::new(),
                        },
                    ));
                }
                Kind::Tool | Kind::Skill => {}
            }
        }

        // Build Rules row if any ProjectInstructions arrived.
        let total_rule_files = extracted_rules.len();
        let rules_row = if extracted_rules.is_empty() {
            None
        } else {
            let rules_tokens: u64 = extracted_rules
                .iter()
                .map(|rule| rule.estimated_tokens)
                .sum();
            let (user_rules, project_rules): (Vec<_>, Vec<_>) =
                extracted_rules.into_iter().partition(|r| r.is_user_rule);
            let mut children = Vec::new();
            if !project_rules.is_empty() {
                let tokens = project_rules.iter().map(|r| r.estimated_tokens).sum();
                let content = project_rules
                    .iter()
                    .map(|r| format!("# {}\n{}", r.path, r.content))
                    .collect::<Vec<_>>()
                    .join("\n\n");
                children.push(ReportItem {
                    id: "rule-project".into(),
                    title: t!("conversation_transcript.usage.report.project_rules").into_owned(),
                    badge: (project_rules.len() > 1)
                        .then(|| (project_rules.len().to_string(), false)),
                    estimated_tokens: tokens,
                    content,
                    children: Vec::new(),
                });
            }
            if !user_rules.is_empty() {
                let tokens = user_rules.iter().map(|r| r.estimated_tokens).sum();
                let content = user_rules
                    .iter()
                    .map(|r| format!("# {}\n{}", r.path, r.content))
                    .collect::<Vec<_>>()
                    .join("\n\n");
                children.push(ReportItem {
                    id: "rule-user".into(),
                    title: t!("conversation_transcript.usage.report.user_rules").into_owned(),
                    badge: (user_rules.len() > 1).then(|| (user_rules.len().to_string(), false)),
                    estimated_tokens: tokens,
                    content,
                    children: Vec::new(),
                });
            }
            Some(ReportRow {
                id: "rules".into(),
                stone_id: "sys_rules".into(),
                icon: crate::icons::FOLDER,
                color: palette.rules_dot,
                title: t!("conversation_transcript.usage.report.rules_label").into_owned(),
                sub: Some(
                    if total_rule_files == 1 {
                        t!(
                            "conversation_transcript.usage.report.files_count.one",
                            count = total_rule_files
                        )
                    } else {
                        t!(
                            "conversation_transcript.usage.report.files_count.other",
                            count = total_rule_files
                        )
                    }
                    .into_owned(),
                ),
                estimated_tokens: rules_tokens,
                content: String::new(),
                content_selector: None,
                children,
            })
        };

        // Build Session rows (Shell, Files & Tools, Dialogue).
        let mut session_rows: Vec<ReportRow> = Vec::new();
        let shell_tokens: u64 = shell_items.iter().map(|i| i.estimated_tokens).sum();
        if !shell_items.is_empty() {
            let count = shell_items.len();
            shell_items.sort_by_key(|a| std::cmp::Reverse(a.estimated_tokens));
            session_rows.push(ReportRow {
                id: "shell".into(),
                stone_id: "shell".into(),
                icon: crate::icons::TERMINAL,
                color: palette.shell_dot,
                title: t!("conversation_transcript.usage.report.session_shell").into_owned(),
                sub: Some(
                    if count == 1 {
                        t!(
                            "conversation_transcript.usage.report.outputs_count.one",
                            count = count
                        )
                    } else {
                        t!(
                            "conversation_transcript.usage.report.outputs_count.other",
                            count = count
                        )
                    }
                    .into_owned(),
                ),
                estimated_tokens: shell_tokens,
                content: String::new(),
                content_selector: None,
                children: shell_items,
            });
        }

        let file_tokens: u64 = file_items.iter().map(|i| i.estimated_tokens).sum();
        if !file_items.is_empty() {
            let count = file_items.len();
            file_items.sort_by_key(|a| std::cmp::Reverse(a.estimated_tokens));
            session_rows.push(ReportRow {
                id: "files".into(),
                stone_id: "files".into(),
                icon: crate::icons::DOCUMENT,
                color: palette.files_dot,
                title: t!("conversation_transcript.usage.report.session_files").into_owned(),
                sub: Some(
                    if count == 1 {
                        t!(
                            "conversation_transcript.usage.report.results_count.one",
                            count = count
                        )
                    } else {
                        t!(
                            "conversation_transcript.usage.report.results_count.other",
                            count = count
                        )
                    }
                    .into_owned(),
                ),
                estimated_tokens: file_tokens,
                content: String::new(),
                content_selector: None,
                children: file_items,
            });
        }

        let mut dialogue_tokens = 0u64;
        if !dialogue_messages.is_empty() {
            let mut turn_groups: Vec<(bool, Vec<ReportItem>)> = Vec::new();
            for (is_user, message) in dialogue_messages {
                if is_user {
                    turn_groups.push((true, vec![message]));
                } else {
                    match turn_groups.last_mut() {
                        Some((true, group)) => group.push(message),
                        _ => match turn_groups.first_mut() {
                            Some((false, group)) => group.push(message),
                            _ => turn_groups.push((false, vec![message])),
                        },
                    }
                }
            }
            let mut turns = Vec::new();
            let mut turn_index = 0usize;
            for (is_turn, group) in turn_groups {
                let tokens: u64 = group.iter().map(|item| item.estimated_tokens).sum();
                let count = group.len();
                let (title, id) = if is_turn {
                    turn_index += 1;
                    (
                        t!(
                            "conversation_transcript.usage.report.turn",
                            index = turn_index
                        )
                        .into_owned(),
                        format!("turn-{}", group[0].id),
                    )
                } else {
                    (
                        t!("conversation_transcript.usage.report.before_first_user_message")
                            .into_owned(),
                        format!("pre-{}", group[0].id),
                    )
                };
                turns.push(ReportItem {
                    id,
                    title,
                    badge: (count > 1).then(|| (count.to_string(), false)),
                    estimated_tokens: tokens,
                    content: String::new(),
                    children: group,
                });
            }
            dialogue_tokens = turns.iter().map(|item| item.estimated_tokens).sum();
            let turn_count = turn_index.max(turns.len());
            let turn_sub = if turn_count == 1 {
                t!(
                    "conversation_transcript.usage.report.turns_count.one",
                    count = turn_count
                )
            } else {
                t!(
                    "conversation_transcript.usage.report.turns_count.other",
                    count = turn_count
                )
            }
            .into_owned();
            session_rows.push(ReportRow {
                id: "dialogue".into(),
                stone_id: "dialogue".into(),
                icon: crate::icons::CHAT_ROUND_LINE,
                color: palette.dialogue_dot,
                title: t!("conversation_transcript.usage.report.session_dialogue").into_owned(),
                sub: Some(turn_sub),
                estimated_tokens: dialogue_tokens,
                content: String::new(),
                content_selector: None,
                children: turns,
            });
        }

        session_rows.sort_by_key(|a| std::cmp::Reverse(a.estimated_tokens));

        // Build Setup & rules rows, sorted descending by tokens.
        let mut setup_rows: Vec<ReportRow> = Vec::new();
        if let Some(row) = tools_row {
            setup_rows.push(row);
        }
        setup_rows.extend(mcp_rows);
        if let Some(row) = system_row {
            setup_rows.push(row);
        }
        if let Some(row) = rules_row {
            setup_rows.push(row);
        }
        if let Some(row) = skills_row {
            setup_rows.push(row);
        }
        setup_rows.sort_by(|a, b| {
            b.estimated_tokens
                .cmp(&a.estimated_tokens)
                .then_with(|| a.title.cmp(&b.title))
        });

        let session_total: u64 = session_rows.iter().map(|r| r.estimated_tokens).sum();
        let setup_total: u64 = setup_rows.iter().map(|r| r.estimated_tokens).sum();
        let entries_total = session_total + setup_total;

        let mut groups = Vec::new();
        if !session_rows.is_empty() {
            groups.push(ReportGroup {
                id: "session",
                title: t!("conversation_transcript.usage.report.group_session").into_owned(),
                total_tokens: session_total,
                rows: session_rows,
            });
        }
        if !setup_rows.is_empty() {
            groups.push(ReportGroup {
                id: "setup",
                title: t!("conversation_transcript.usage.report.group_setup").into_owned(),
                total_tokens: setup_total,
                rows: setup_rows,
            });
        }

        // Build Voronoi stones for non-zero contributors + Free headroom.
        // Pure sub-linear monotonic weights preserve token order strictly.
        let mut stones = Vec::new();
        let stone_weight = |tokens: u64| (tokens as f32).powf(0.76);

        if shell_tokens > 0 {
            let label = t!("conversation_transcript.usage.report.session_shell").into_owned();
            stones.push(GardenStone {
                id: "shell".into(),
                title: label.clone(),
                short: label,
                tokens: shell_tokens,
                fill: palette.shell_fill,
                rim: palette.shell_rim,
                dot: palette.shell_dot,
                glyph: StoneGlyph::None,
                hint: t!("conversation_transcript.usage.report.shell_hint").into_owned(),
                is_free: false,
                visual_weight: stone_weight(shell_tokens),
            });
        }
        if file_tokens > 0 {
            let label = t!("conversation_transcript.usage.report.session_files").into_owned();
            stones.push(GardenStone {
                id: "files".into(),
                title: label.clone(),
                short: label,
                tokens: file_tokens,
                fill: palette.files_fill,
                rim: palette.files_rim,
                dot: palette.files_dot,
                glyph: StoneGlyph::None,
                hint: t!("conversation_transcript.usage.report.files_hint").into_owned(),
                is_free: false,
                visual_weight: stone_weight(file_tokens),
            });
        }
        if dialogue_tokens > 0 {
            let label = t!("conversation_transcript.usage.report.session_dialogue").into_owned();
            stones.push(GardenStone {
                id: "dialogue".into(),
                title: label.clone(),
                short: label,
                tokens: dialogue_tokens,
                fill: palette.dialogue_fill,
                rim: palette.dialogue_rim,
                dot: palette.dialogue_dot,
                glyph: StoneGlyph::None,
                hint: t!("conversation_transcript.usage.report.dialogue_hint").into_owned(),
                is_free: false,
                visual_weight: stone_weight(dialogue_tokens),
            });
        }
        if let Some(tools) = groups
            .iter()
            .flat_map(|g| g.rows.iter())
            .find(|r| r.id == "tools")
            && tools.estimated_tokens > 0
        {
            let count = tools.children.len();
            let hint = if count == 1 {
                t!(
                    "conversation_transcript.usage.report.tools_hint.one",
                    count = count
                )
            } else {
                t!(
                    "conversation_transcript.usage.report.tools_hint.other",
                    count = count
                )
            }
            .into_owned();
            stones.push(GardenStone {
                id: "tools".into(),
                title: tools.title.clone(),
                short: t!("conversation_transcript.usage.report.tools_stone").into_owned(),
                tokens: tools.estimated_tokens,
                fill: palette.tools_fill,
                rim: palette.tools_rim,
                dot: palette.tools_dot,
                glyph: StoneGlyph::None,
                hint,
                is_free: false,
                visual_weight: stone_weight(tools.estimated_tokens),
            });
        }
        let mcp_tokens: u64 = groups
            .iter()
            .flat_map(|g| g.rows.iter())
            .filter(|r| r.stone_id == "mcp")
            .map(|r| r.estimated_tokens)
            .sum();
        if mcp_tokens > 0 {
            let mcp_title = if mcp_server_count > 1 {
                t!(
                    "conversation_transcript.usage.report.mcp_servers_title.other",
                    count = mcp_server_count
                )
                .into_owned()
            } else {
                single_mcp_title.unwrap_or_else(|| {
                    t!("conversation_transcript.usage.category.mcp").into_owned()
                })
            };
            let mcp_hint = if mcp_has_loading_state {
                t!(
                    "conversation_transcript.usage.report.mcp_loaded_ratio",
                    loaded = mcp_loaded_total,
                    total = mcp_tools_total
                )
                .into_owned()
            } else if mcp_tools_total == 1 {
                t!(
                    "conversation_transcript.usage.report.mcp_tools_count.one",
                    count = mcp_tools_total
                )
                .into_owned()
            } else {
                t!(
                    "conversation_transcript.usage.report.mcp_tools_count.other",
                    count = mcp_tools_total
                )
                .into_owned()
            };
            stones.push(GardenStone {
                id: "mcp".into(),
                title: mcp_title,
                short: t!("conversation_transcript.usage.category.mcp").into_owned(),
                tokens: mcp_tokens,
                fill: palette.mcp_fill,
                rim: palette.mcp_rim,
                dot: palette.mcp_dot,
                glyph: StoneGlyph::None,
                hint: mcp_hint,
                is_free: false,
                visual_weight: stone_weight(mcp_tokens),
            });
        }
        let sys_rules_rows: Vec<&ReportRow> = groups
            .iter()
            .flat_map(|g| g.rows.iter())
            .filter(|r| r.stone_id == "sys_rules")
            .collect();
        let sys_rules_tokens: u64 = sys_rules_rows.iter().map(|r| r.estimated_tokens).sum();
        if sys_rules_tokens > 0 {
            let mut parts: Vec<String> = Vec::new();
            if sys_rules_rows.iter().any(|r| r.id == "system") {
                parts.push(t!("conversation_transcript.usage.report.system_prompt").into_owned());
            }
            if total_rule_files > 0 {
                parts.push(
                    if total_rule_files == 1 {
                        t!(
                            "conversation_transcript.usage.report.rules_count.one",
                            count = total_rule_files
                        )
                    } else {
                        t!(
                            "conversation_transcript.usage.report.rules_count.other",
                            count = total_rule_files
                        )
                    }
                    .into_owned(),
                );
            }
            if skill_count > 0 {
                parts.push(
                    if skill_count == 1 {
                        t!(
                            "conversation_transcript.usage.report.skills_count.one",
                            count = skill_count
                        )
                    } else {
                        t!(
                            "conversation_transcript.usage.report.skills_count.other",
                            count = skill_count
                        )
                    }
                    .into_owned(),
                );
            }
            let sys_rules_hint = parts.join(" · ");
            stones.push(GardenStone {
                id: "sys_rules".into(),
                title: t!("conversation_transcript.usage.report.sys_rules_stone_full").into_owned(),
                short: t!("conversation_transcript.usage.report.sys_rules_stone").into_owned(),
                tokens: sys_rules_tokens,
                fill: palette.sys_rules_fill,
                rim: palette.sys_rules_rim,
                dot: palette.sys_rules_dot,
                glyph: StoneGlyph::None,
                hint: sys_rules_hint,
                is_free: false,
                visual_weight: stone_weight(sys_rules_tokens),
            });
        }

        // Restrain Zen dots to at most the top 3 active stones by weight rank.
        let mut ranked_indices: Vec<usize> = (0..stones.len()).collect();
        ranked_indices.sort_by(|&a, &b| {
            stones[b]
                .visual_weight
                .partial_cmp(&stones[a].visual_weight)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| stones[a].id.cmp(&stones[b].id))
        });
        for (rank, idx) in ranked_indices.into_iter().take(3).enumerate() {
            stones[idx].glyph = match rank {
                0 => StoneGlyph::Solid,
                1 => StoneGlyph::Half,
                _ => StoneGlyph::Hollow,
            };
        }

        let used_for_window = occupancy.tokens.max(entries_total);
        let free_tokens = occupancy
            .window
            .filter(|window| *window > used_for_window)
            .map(|window| window - used_for_window);

        if let Some(free) = free_tokens
            && let Some(window) = occupancy.window
            && window > 0
            && !stones.is_empty()
        {
            let active_weight_sum: f32 = stones.iter().map(|s| s.visual_weight).sum();
            let true_free_ratio = free as f32 / window as f32;
            let visual_free_share = (true_free_ratio * 0.9).clamp(0.06, 0.17);
            let free_weight = active_weight_sum * (visual_free_share / (1.0 - visual_free_share));
            let free_label = t!("conversation_transcript.usage.report.free_stone").into_owned();
            stones.push(GardenStone {
                id: "free".into(),
                title: free_label.clone(),
                short: free_label,
                tokens: free,
                fill: palette.free_fill,
                rim: palette.free_rim,
                dot: palette.free_dot,
                glyph: StoneGlyph::None,
                hint: t!("conversation_transcript.usage.report.free_stone_hint").into_owned(),
                is_free: true,
                visual_weight: free_weight,
            });
        }

        let model_label = if snapshot.model.is_empty() {
            "—".to_string()
        } else {
            snapshot.model.clone()
        };
        ReportModel {
            stones,
            groups,
            entries_total,
            free_tokens,
            model_label,
            request_badge: Self::request_badge(snapshot),
            loading_mcp_servers: snapshot.loading_mcp_servers.clone(),
        }
    }

    fn format_tool_content(content: &str) -> String {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(content) else {
            return content.to_string();
        };
        let Some(description) = value
            .get("description")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|desc| !desc.is_empty())
        else {
            return content.to_string();
        };
        if let Some(params) = value.get("parameters")
            && let Ok(pretty_params) = serde_json::to_string_pretty(params)
        {
            format!("{description}\n\n{pretty_params}")
        } else {
            description.to_string()
        }
    }

    /// Report body text as a run of the window's text selection (GPUI Kit's
    /// [`SelectableText`]), laid out in the ambient text style.
    fn selectable_text(id: String, text: &str, order: &mut u64, theme: &Theme) -> SelectableText {
        let document_order = *order;
        *order += 1;
        SelectableText::new(id, text.to_owned())
            .document_order(document_order)
            .selection_color(theme.selection)
    }
}

/// Everything one render pass needs, cloned out of the panel entity before
/// the layout callback runs. The container query is `FnOnce` and `'static`,
/// so the selected narrow/wide tree — and only that tree — is built inside it
/// without holding a borrow on the panel.
struct PanelView {
    report: Arc<ReportModel>,
    palette: KansoPalette,
    theme: Theme,
    occupancy: Occupancy,
    cache_hit: Option<f64>,
    location: String,
    expanded: HashSet<String>,
    selected_stone: Option<String>,
    hovered_stone: Option<String>,
    hovered_row: Option<String>,
    hover_local: Option<(f32, f32)>,
    panel: Entity<ContextUsagePanel>,
    focus_handle: FocusHandle,
    voronoi_cache: Rc<RefCell<Option<CachedVoronoi>>>,
    garden_bounds: Rc<Cell<Bounds<gpui::Pixels>>>,
}

fn row_is_hovered(
    hovered_row: Option<&str>,
    hovered_stone: Option<&str>,
    row_id: &str,
    stone_id: &str,
) -> bool {
    match hovered_row {
        Some(hid) => hid == row_id,
        None => hovered_stone == Some(stone_id),
    }
}

impl PanelView {
    fn render_summary(&self) -> gpui::Stateful<Div> {
        let theme = &self.theme;
        let palette = &self.palette;
        let (pct_prefix, occ_base, cache_label) =
            summary_occupancy_parts(&self.occupancy, self.cache_hit);
        let loading = (!self.report.loading_mcp_servers.is_empty())
            .then(|| self.report.loading_mcp_servers.join(", "));
        div()
            .id("context-usage-summary")
            .debug_selector(|| "context-usage-summary".into())
            .flex_none()
            .w_full()
            .px(px(16.0))
            .pt(px(12.0))
            .pb(px(12.0))
            .border_b_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .gap(px(9.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_x(px(8.0))
                    .gap_y(px(5.0))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(7.0))
                            .child(
                                div()
                                    .flex_none()
                                    .size(px(7.0))
                                    .rounded(px(999.0))
                                    .bg(palette.shell_dot),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(crate::typography::ui_rems(12.5))
                                    .text_color(theme.text_muted)
                                    .child(self.location.clone()),
                            ),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex_shrink(1.0)
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .flex_none()
                                    .px(px(6.0))
                                    .py(px(1.5))
                                    .rounded(px(4.0))
                                    .bg(theme.ink(0.03))
                                    .border_1()
                                    .border_color(theme.border)
                                    .font_family(theme.font_mono.clone())
                                    .text_size(crate::typography::ui_rems(10.5))
                                    .text_color(theme.text_muted)
                                    .child(self.report.request_badge.clone()),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .max_w(px(140.0))
                                    .truncate()
                                    .px(px(7.0))
                                    .py(px(1.5))
                                    .rounded(px(5.0))
                                    .bg(theme.ink(0.045))
                                    .border_1()
                                    .border_color(theme.border)
                                    .font_family(theme.font_mono.clone())
                                    .text_size(crate::typography::ui_rems(11.0))
                                    .text_color(theme.text_muted)
                                    .child(self.report.model_label.clone()),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex_none()
                            .pt(px(1.5))
                            .child(occupancy_ring(self.occupancy.fraction(), theme)),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_baseline()
                            .gap_x(px(10.0))
                            .gap_y(px(2.0))
                            .font_family(theme.font_mono.clone())
                            .text_size(crate::typography::ui_rems(12.5))
                            .children(pct_prefix.map(|pct| {
                                div()
                                    .flex_none()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .child(format!("{pct} ·"))
                            }))
                            .child(
                                div()
                                    .flex_none()
                                    .text_color(theme.text_muted)
                                    .child(occ_base),
                            )
                            .children(cache_label.map(|cache| {
                                div().flex_none().text_color(theme.text_faint).child(cache)
                            })),
                    ),
            )
            .children(loading.map(|servers| {
                div()
                    .debug_selector(|| "context-usage-mcp-loading".into())
                    .w_full()
                    .min_w_0()
                    .px(px(8.0))
                    .py(px(3.5))
                    .rounded(px(5.0))
                    .bg(theme.ink(0.035))
                    .border_1()
                    .border_color(theme.border)
                    .text_size(crate::typography::ui_rems(11.0))
                    .text_color(theme.text_muted)
                    .child(div().w_full().min_w_0().truncate().child(t!(
                        "conversation_transcript.usage.report.mcp_loading",
                        servers = servers
                    )))
            }))
            .when(self.occupancy.estimated, |el| {
                el.child(
                    div()
                        .text_size(crate::typography::ui_rems(11.5))
                        .text_color(theme.text_muted)
                        .child(t!("conversation_transcript.usage.note.estimated")),
                )
            })
    }

    fn render_garden(&self, wide: bool) -> Div {
        let theme = &self.theme;
        let palette = self.palette.clone();
        let report = &self.report;
        let mark = estimated_mark(self.occupancy.estimated);
        let used_total_for_window = self.occupancy.tokens.max(report.entries_total);
        let used_summary = match report.free_tokens {
            Some(free) => t!(
                "conversation_transcript.usage.report.garden_summary_with_free",
                used = format!("{mark}{}", compact_tokens(used_total_for_window)),
                free = format!("{mark}{}", compact_tokens(free))
            )
            .into_owned(),
            None => t!(
                "conversation_transcript.usage.report.garden_summary_used_only",
                used = format!("{mark}{}", compact_tokens(used_total_for_window))
            )
            .into_owned(),
        };
        let gap_note = unreported_gap(self.occupancy.tokens, report.entries_total).map(|gap| {
            if report.entries_total > 0 {
                t!(
                    "conversation_transcript.usage.report.unreported_gap",
                    gap = compact_tokens(gap),
                    entries = compact_tokens(report.entries_total)
                )
                .into_owned()
            } else {
                t!(
                    "conversation_transcript.usage.report.unreported_gap_only",
                    gap = compact_tokens(gap)
                )
                .into_owned()
            }
        });
        let empty_copy = report.stones.is_empty().then(|| {
            match report.free_tokens.or_else(|| {
                self.occupancy
                    .window
                    .filter(|w| *w > used_total_for_window)
                    .map(|w| w - used_total_for_window)
            }) {
                Some(free) => t!(
                    "conversation_transcript.usage.report.empty_garden_with_free",
                    free = format!("{mark}{}", compact_tokens(free))
                )
                .into_owned(),
                None => t!("conversation_transcript.usage.report.empty_garden").into_owned(),
            }
        });

        let header = div()
            .flex()
            .flex_row()
            .items_baseline()
            .justify_between()
            .gap(px(8.0))
            .child(
                div()
                    .text_size(crate::typography::ui_rems(12.0))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme.text_muted)
                    .child(t!("conversation_transcript.usage.report.chart_used_title")),
            )
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .font_family(theme.font_mono.clone())
                    .text_size(crate::typography::ui_rems(11.0))
                    .text_color(theme.text_muted)
                    .child(used_summary),
            );

        let report_for_query = Arc::clone(report);
        let palette_for_query = palette.clone();
        let theme_for_query = self.theme.clone();
        let selected_stone = self.selected_stone.clone();
        let hovered_stone = self.hovered_stone.clone();
        let hover_local = self.hover_local;
        let cache = Rc::clone(&self.voronoi_cache);
        let garden_bounds = Rc::clone(&self.garden_bounds);
        let used_total = report.entries_total;
        let window_total = self.occupancy.window;
        let panel = self.panel.clone();
        let focus_handle = self.focus_handle.clone();
        let empty_text = empty_copy.clone();

        let frame_contents = container_query(move |garden_size, _, _| {
            let w = f32::from(garden_size.width).max(1.0);
            let h = f32::from(garden_size.height).max(1.0);

            if let Some(empty_label) = empty_text.as_ref() {
                let sand_cells = voronoi::compute_weighted_voronoi(
                    &[voronoi::VoronoiInput {
                        id: "free".into(),
                        visual_weight: 1.0,
                        is_free: true,
                    }],
                    w,
                    h,
                );
                let paint_palette = palette_for_query.clone();
                let sand_canvas = canvas(
                    |_, _, _| (),
                    move |bounds, _, window, _| {
                        let origin = bounds.origin;
                        for cell in &sand_cells {
                            let mut fill_builder = PathBuilder::fill();
                            if voronoi::append_rounded_stone_path(
                                &cell.polygon,
                                origin,
                                15.0,
                                &mut fill_builder,
                            ) && let Ok(path) = fill_builder.build()
                            {
                                window.paint_path(path, paint_palette.free_fill);
                            }
                            for (idx, ripple) in cell.ripples.iter().enumerate() {
                                let mut r_builder = PathBuilder::stroke(px(1.0));
                                let r_radius = (15.0 - (idx as f32 + 1.0) * 1.9).max(4.0);
                                if voronoi::append_rounded_stone_path(
                                    ripple,
                                    origin,
                                    r_radius,
                                    &mut r_builder,
                                ) && let Ok(path) = r_builder.build()
                                {
                                    window.paint_path(path, paint_palette.free_ripple);
                                }
                            }
                            let mut stroke_builder = PathBuilder::stroke(px(1.0));
                            if voronoi::append_rounded_stone_path(
                                &cell.polygon,
                                origin,
                                15.0,
                                &mut stroke_builder,
                            ) && let Ok(path) = stroke_builder.build()
                            {
                                window.paint_path(path, paint_palette.free_rim);
                            }
                        }
                    },
                )
                .absolute()
                .inset_0();
                return div()
                    .debug_selector(|| "context-usage-garden-empty".into())
                    .relative()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(sand_canvas)
                    .child(
                        div()
                            .relative()
                            .px(px(12.0))
                            .py(px(5.0))
                            .rounded(px(999.0))
                            .bg(palette_for_query.free_fill.opacity(0.92))
                            .font_family(theme_for_query.font_mono.clone())
                            .text_size(crate::typography::ui_rems(11.5))
                            .text_color(palette_for_query.free_title)
                            .child(empty_label.clone()),
                    )
                    .into_any_element();
            }

            let cells = resolve_voronoi_cells(&cache, &report_for_query.stones, w, h);
            let layouts: Vec<Option<StoneLabelLayout>> = cells
                .iter()
                .map(|cell| {
                    let glyph = report_for_query
                        .stone_by_id(&cell.id)
                        .map_or(StoneGlyph::None, |stone| stone.glyph);
                    stone_label_layout(cell, glyph)
                })
                .collect();

            let paint_cells = Arc::clone(&cells);
            let paint_layouts = layouts.clone();
            let paint_report = Arc::clone(&report_for_query);
            let paint_palette = palette_for_query.clone();
            let paint_sel = selected_stone.clone();
            let paint_hover = hovered_stone.clone();
            let paint_bounds = Rc::clone(&garden_bounds);

            let voronoi_canvas = canvas(
                move |bounds, _, _| {
                    paint_bounds.set(bounds);
                },
                move |bounds, _, window, _| {
                    let origin = bounds.origin;
                    for (cell, layout) in paint_cells.iter().zip(paint_layouts.iter()) {
                        let Some(stone) = paint_report.stone_by_id(&cell.id) else {
                            continue;
                        };
                        let is_hovered = paint_hover.as_deref() == Some(cell.id.as_str());
                        let is_selected =
                            !cell.is_free && paint_sel.as_deref() == Some(cell.id.as_str());
                        let is_dimmed = paint_hover.as_deref().is_some_and(|hid| hid != cell.id);
                        let fill_alpha = if is_dimmed { HOVER_DIM_FILL_ALPHA } else { 1.0 };
                        let mut fill_color = if is_selected {
                            stone.fill.blend(paint_palette.selected_rim.opacity(0.10))
                        } else {
                            stone.fill
                        };
                        fill_color = fill_color.opacity(fill_alpha);

                        let mut fill_builder = PathBuilder::fill();
                        if voronoi::append_rounded_stone_path(
                            &cell.polygon,
                            origin,
                            15.0,
                            &mut fill_builder,
                        ) && let Ok(path) = fill_builder.build()
                        {
                            window.paint_path(path, fill_color);
                        }

                        if cell.is_free {
                            for (idx, ripple) in cell.ripples.iter().enumerate() {
                                let mut r_builder = PathBuilder::stroke(px(1.0));
                                let r_radius = (15.0 - (idx as f32 + 1.0) * 1.9).max(4.0);
                                if voronoi::append_rounded_stone_path(
                                    ripple,
                                    origin,
                                    r_radius,
                                    &mut r_builder,
                                ) && let Ok(path) = r_builder.build()
                                {
                                    window.paint_path(
                                        path,
                                        paint_palette.free_ripple.opacity(fill_alpha),
                                    );
                                }
                            }
                        }

                        let rim_width = if is_selected {
                            if is_hovered { 2.0 } else { 1.8 }
                        } else if is_hovered {
                            1.6
                        } else {
                            1.0
                        };
                        let rim_color = if is_selected {
                            if is_dimmed {
                                Hsla {
                                    a: paint_palette.selected_rim.a * fill_alpha,
                                    ..paint_palette.selected_rim
                                }
                            } else {
                                paint_palette.selected_rim
                            }
                        } else if is_hovered {
                            paint_palette.hover_rim
                        } else {
                            Hsla {
                                a: stone.rim.a * if is_dimmed { 0.55 } else { 1.0 },
                                ..stone.rim
                            }
                        };
                        let mut stroke_builder = PathBuilder::stroke(px(rim_width));
                        if voronoi::append_rounded_stone_path(
                            &cell.polygon,
                            origin,
                            15.0,
                            &mut stroke_builder,
                        ) && let Ok(path) = stroke_builder.build()
                        {
                            window.paint_path(path, rim_color);
                        }

                        if let Some(layout) = layout.as_ref()
                            && let Some((gx_off, gy_off)) = layout.glyph_center
                        {
                            let gx = origin.x + px(gx_off);
                            let gy = origin.y + px(gy_off);
                            let g_color = paint_palette.glyph_color.opacity(fill_alpha);
                            match stone.glyph {
                                StoneGlyph::Solid => {
                                    window.paint_quad(gpui::quad(
                                        Bounds::new(
                                            point(gx - px(3.5), gy - px(3.5)),
                                            size(px(7.0), px(7.0)),
                                        ),
                                        gpui::Corners::all(px(3.5)),
                                        g_color,
                                        px(0.0),
                                        gpui::transparent_black(),
                                        gpui::BorderStyle::default(),
                                    ));
                                }
                                StoneGlyph::Hollow => {
                                    window.paint_quad(gpui::quad(
                                        Bounds::new(
                                            point(gx - px(3.5), gy - px(3.5)),
                                            size(px(7.0), px(7.0)),
                                        ),
                                        gpui::Corners::all(px(3.5)),
                                        gpui::transparent_black(),
                                        px(1.3),
                                        g_color,
                                        gpui::BorderStyle::default(),
                                    ));
                                }
                                StoneGlyph::Half => {
                                    window.paint_quad(gpui::quad(
                                        Bounds::new(
                                            point(gx - px(3.5), gy - px(3.5)),
                                            size(px(7.0), px(7.0)),
                                        ),
                                        gpui::Corners::all(px(3.5)),
                                        gpui::transparent_black(),
                                        px(1.2),
                                        g_color,
                                        gpui::BorderStyle::default(),
                                    ));
                                    let mut half = PathBuilder::fill();
                                    let steps = 10;
                                    half.move_to(point(gx, gy - px(3.5)));
                                    for step in 0..=steps {
                                        let theta = -std::f32::consts::FRAC_PI_2
                                            + std::f32::consts::PI * (step as f32 / steps as f32);
                                        half.line_to(point(
                                            gx + px(3.5 * theta.cos()),
                                            gy + px(3.5 * theta.sin()),
                                        ));
                                    }
                                    half.close();
                                    if let Ok(path) = half.build() {
                                        window.paint_path(path, g_color);
                                    }
                                }
                                StoneGlyph::None => {}
                            }
                        }
                    }
                },
            )
            .absolute()
            .inset_0();

            let label_overlays: Vec<AnyElement> = cells
                .iter()
                .zip(layouts.iter())
                .filter_map(|(cell, layout)| {
                    let layout = layout.as_ref()?;
                    let stone = report_for_query.stone_by_id(&cell.id)?;
                    let is_dimmed = hovered_stone.as_deref().is_some_and(|hid| hid != cell.id);
                    let dim_alpha = if is_dimmed {
                        HOVER_DIM_LABEL_ALPHA
                    } else {
                        1.0
                    };
                    let (title_base, token_base) = if cell.is_free {
                        (palette_for_query.free_title, palette_for_query.free_tokens)
                    } else {
                        (
                            palette_for_query.stone_title,
                            palette_for_query.stone_tokens,
                        )
                    };
                    let title_color = title_base.opacity(dim_alpha);
                    let token_color = token_base.opacity(dim_alpha);
                    let tokens_text = compact_tokens(stone.tokens);
                    let left = layout.center_x - layout.box_width / 2.0;
                    let mut label = div()
                        .absolute()
                        .left(px(left))
                        .top(px(layout.top))
                        .w(px(layout.box_width))
                        .flex()
                        .flex_col()
                        .items_center();
                    match layout.tier {
                        LabelTier::Full => {
                            label = label
                                .gap(px(1.0))
                                .child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .truncate()
                                        .text_center()
                                        .line_height(px(16.0))
                                        .text_size(crate::typography::ui_rems(12.5))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(title_color)
                                        .child(stone.short.clone()),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .truncate()
                                        .text_center()
                                        .font_family(theme_for_query.font_mono.clone())
                                        .line_height(px(15.0))
                                        .text_size(crate::typography::ui_rems(11.5))
                                        .text_color(token_color)
                                        .child(tokens_text),
                                );
                        }
                        LabelTier::Compact => {
                            label = label
                                .gap(px(1.0))
                                .child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .truncate()
                                        .text_center()
                                        .line_height(px(14.0))
                                        .text_size(crate::typography::ui_rems(11.0))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(title_color)
                                        .child(stone.short.clone()),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .truncate()
                                        .text_center()
                                        .font_family(theme_for_query.font_mono.clone())
                                        .line_height(px(13.0))
                                        .text_size(crate::typography::ui_rems(10.5))
                                        .text_color(token_color)
                                        .child(tokens_text),
                                );
                        }
                        LabelTier::TokensOnly => {
                            label = label.child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .truncate()
                                    .text_center()
                                    .font_family(theme_for_query.font_mono.clone())
                                    .line_height(px(13.0))
                                    .text_size(crate::typography::ui_rems(10.0))
                                    .text_color(token_color)
                                    .child(tokens_text),
                            );
                        }
                    }
                    Some(label.into_any_element())
                })
                .collect();

            let tooltip = hover_local.and_then(|anchor| {
                let hid = hovered_stone.as_deref()?;
                let stone = report_for_query.stone_by_id(hid)?;
                let placement = tooltip_placement(anchor, w, h)?;
                let share_text = stone_share_text(stone, used_total, window_total);
                let sub_line = if stone.hint.is_empty() {
                    share_text
                } else {
                    format!("{share_text} · {}", stone.hint)
                };
                let tip = div()
                    .debug_selector(|| "context-usage-tooltip".into())
                    .absolute()
                    .top(px(placement.top))
                    .when(placement.align_right, |el| el.right(px(placement.right)))
                    .when(!placement.align_right, |el| el.left(px(placement.left)))
                    .max_w(px(placement.width))
                    .px(px(9.0))
                    .py(px(6.0))
                    .rounded(px(7.0))
                    .bg(theme_for_query.glass_overlay())
                    .border_1()
                    .border_color(theme_for_query.border_strong)
                    .when(!theme_for_query.is_frost(), |el| el.shadow_md())
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .min_w_0()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .flex_none()
                                            .size(px(6.5))
                                            .rounded(px(999.0))
                                            .bg(stone.dot),
                                    )
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .line_height(px(15.0))
                                            .text_size(crate::typography::ui_rems(11.5))
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(theme_for_query.text)
                                            .child(stone.title.clone()),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .font_family(theme_for_query.font_mono.clone())
                                    .line_height(px(15.0))
                                    .text_size(crate::typography::ui_rems(11.0))
                                    .text_color(theme_for_query.text)
                                    .child(compact_tokens(stone.tokens)),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .line_height(px(13.5))
                            .text_size(crate::typography::ui_rems(10.5))
                            .text_color(theme_for_query.text_muted)
                            .child(sub_line),
                    );
                Some(tip.into_any_element())
            });

            let cells_move = Arc::clone(&cells);
            let bounds_move = Rc::clone(&garden_bounds);
            let panel_move = panel.clone();

            let cells_click = Arc::clone(&cells);
            let bounds_click = Rc::clone(&garden_bounds);
            let panel_click = panel.clone();
            let report_click = Arc::clone(&report_for_query);
            let focus_click = focus_handle.clone();

            let panel_leave = panel.clone();

            div()
                .id("context-usage-garden-hit")
                .relative()
                .size_full()
                .cursor_pointer()
                .on_hover(move |hovered: &bool, _, cx| {
                    if !*hovered {
                        panel_leave.update(cx, |this, cx| {
                            if this.hover_local.is_some() {
                                this.hovered_stone = None;
                                this.hover_local = None;
                                cx.notify();
                            }
                        });
                    }
                })
                .on_mouse_move(move |event: &MouseMoveEvent, _, cx| {
                    let b = bounds_move.get();
                    let local = (
                        f32::from(event.position.x - b.origin.x),
                        f32::from(event.position.y - b.origin.y),
                    );
                    let hit = cells_move
                        .iter()
                        .find(|c| voronoi::point_in_polygon(local, &c.polygon))
                        .map(|c| c.id.clone());
                    panel_move.update(cx, |this, cx| {
                        let stone_changed = this.hovered_stone != hit;
                        let row_cleared = this.hovered_row.is_some();
                        let local_changed = match (&hit, this.hover_local) {
                            (Some(_), Some(prev)) => {
                                (prev.0 - local.0).abs() >= HOVER_MOVE_NOTIFY_PX
                                    || (prev.1 - local.1).abs() >= HOVER_MOVE_NOTIFY_PX
                            }
                            (Some(_), None) => true,
                            (None, Some(_)) => true,
                            (None, None) => false,
                        };
                        if stone_changed || local_changed || row_cleared {
                            let hovered = hit.is_some();
                            this.hovered_stone = hit;
                            this.hover_local = hovered.then_some(local);
                            this.hovered_row = None;
                            cx.notify();
                        }
                    });
                })
                .on_mouse_down(MouseButton::Left, move |event, window, cx| {
                    focus_click.focus(window, cx);
                    let b = bounds_click.get();
                    let local = (
                        f32::from(event.position.x - b.origin.x),
                        f32::from(event.position.y - b.origin.y),
                    );
                    let Some(hit) = cells_click
                        .iter()
                        .find(|c| voronoi::point_in_polygon(local, &c.polygon))
                    else {
                        return;
                    };
                    let stone_id = hit.id.clone();
                    let is_free = hit.is_free;
                    let rows: Vec<String> = report_click
                        .rows_for_stone(&stone_id)
                        .map(|row| row.id.clone())
                        .collect();
                    panel_click.update(cx, |this, cx| {
                        this.pending_scroll = None;
                        if is_free {
                            this.selected_stone = None;
                        } else if this.selected_stone.as_deref() == Some(stone_id.as_str()) {
                            this.selected_stone = None;
                            for row_id in &rows {
                                this.expanded.remove(row_id);
                            }
                        } else {
                            this.selected_stone = Some(stone_id);
                            for row_id in &rows {
                                this.expanded.insert(row_id.clone());
                            }
                            if let Some(first) = rows.first() {
                                this.pending_scroll = Some(first.clone());
                            }
                        }
                        cx.notify();
                    });
                })
                .child(voronoi_canvas)
                .children(label_overlays)
                .children(tooltip)
                .into_any_element()
        });

        let mut frame = div()
            .id("context-usage-garden")
            .debug_selector(|| "context-usage-garden".into())
            .relative()
            .w_full()
            .rounded(px(13.0))
            .overflow_hidden()
            .bg(palette.frame_bg)
            .border_1()
            .border_color(theme.border)
            .child(frame_contents);
        if wide {
            frame = frame.flex_1().min_h(px(140.0));
        } else {
            frame = frame.h(px(226.0));
        }

        div()
            .w_full()
            .when(wide, |el| el.flex_1().min_h_0())
            .px(px(16.0))
            .pt(px(12.0))
            .pb(px(12.0))
            .flex()
            .flex_col()
            .gap(px(7.0))
            .child(header)
            .child(frame)
            .children(gap_note.map(|note| {
                div()
                    .debug_selector(|| "context-usage-unreported-note".into())
                    .w_full()
                    .min_w_0()
                    .truncate()
                    .font_family(theme.font_mono.clone())
                    .text_size(crate::typography::ui_rems(10.5))
                    .text_color(theme.text_muted)
                    .child(note)
            }))
    }

    fn render_group_header(&self, group: &ReportGroup) -> gpui::Stateful<Div> {
        let theme = &self.theme;
        let group_id = group.id;
        div()
            .id(SharedString::from(format!(
                "context-usage-group-{group_id}"
            )))
            .debug_selector(move || format!("context-usage-group-{group_id}"))
            .w_full()
            .px(px(4.0))
            .pt(px(6.0))
            .pb(px(6.0))
            .border_b_1()
            .border_color(theme.border)
            .flex()
            .flex_row()
            .items_baseline()
            .justify_between()
            .gap(px(8.0))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(crate::typography::ui_rems(12.0))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme.text_muted)
                    .child(group.title.clone()),
            )
            .child(
                div()
                    .flex_none()
                    .font_family(theme.font_mono.clone())
                    .text_size(crate::typography::ui_rems(12.0))
                    .text_color(theme.text_muted)
                    .child(compact_tokens(group.total_tokens)),
            )
    }

    fn render_item(&self, item: &ReportItem, parent: &str, order: &mut u64) -> Div {
        let theme = &self.theme;
        let expanded = self.expanded.contains(&item.id);
        let item_id = item.id.clone();
        let selector_id = item_id.clone();
        let caret = if expanded {
            crate::icons::CARET_DOWN
        } else {
            crate::icons::CARET_RIGHT
        };
        let click_panel = self.panel.clone();

        let header = div()
            .id(SharedString::from(format!("context-entry-{item_id}")))
            .debug_selector(move || format!("context-entry-{selector_id}"))
            .w_full()
            .min_h(px(29.0))
            .px(px(6.0))
            .py(px(3.0))
            .rounded(px(5.0))
            .cursor_pointer()
            .hover(|style| style.bg(theme.ink(0.035)))
            .on_click(move |_, _, cx| {
                click_panel.update(cx, |this, cx| {
                    if !this.expanded.insert(item_id.clone()) {
                        this.expanded.remove(&item_id);
                    }
                    cx.notify();
                });
            })
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(7.0))
                    .child(
                        crate::icons::icon(caret)
                            .size(px(8.0))
                            .text_color(theme.text_faint),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(crate::typography::ui_rems(12.0))
                            .text_color(theme.text_muted)
                            .child(item.title.clone()),
                    )
                    .children(item.badge.as_ref().map(|(label, is_loaded)| {
                        let (bg, fg) = if *is_loaded {
                            (
                                theme.success.opacity(0.14),
                                if theme.appearance.is_dark() {
                                    theme.success_muted
                                } else {
                                    theme.success
                                },
                            )
                        } else {
                            (theme.ink(0.045), theme.text_muted)
                        };
                        div()
                            .flex_none()
                            .px(px(5.0))
                            .py(px(1.0))
                            .rounded(px(4.0))
                            .bg(bg)
                            .font_family(theme.font_mono.clone())
                            .text_size(crate::typography::ui_rems(10.0))
                            .text_color(fg)
                            .child(label.clone())
                    })),
            )
            .child(
                div()
                    .flex_none()
                    .font_family(theme.font_mono.clone())
                    .text_size(crate::typography::ui_rems(11.5))
                    .text_color(theme.text_muted)
                    .child(compact_tokens(item.estimated_tokens)),
            );

        let path = format!("{parent}/{}", item.id);
        let mut row = div().w_full().flex().flex_col().child(header);
        if expanded && !item.content.is_empty() {
            let content_id = item.id.clone();
            row = row.child(
                div()
                    .debug_selector(move || format!("context-content-{content_id}"))
                    .w_full()
                    .mt(px(2.0))
                    .mb(px(8.0))
                    .px(px(11.0))
                    .py(px(9.0))
                    .rounded(px(Theme::CONTROL_RADIUS))
                    .bg(theme.ink(0.035))
                    .border_1()
                    .border_color(theme.border)
                    .font_family(theme.font_mono.clone())
                    .text_size(crate::typography::ui_rems(11.5))
                    .line_height(gpui::relative(1.5))
                    .text_color(theme.text_muted)
                    .child(ContextUsagePanel::selectable_text(
                        format!("{path}-content"),
                        &item.content,
                        order,
                        theme,
                    )),
            );
        }
        if expanded && !item.children.is_empty() {
            row = row.child(
                div()
                    .w_full()
                    .pl(px(14.0))
                    .pb(px(4.0))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .children(
                        item.children
                            .iter()
                            .map(|child| self.render_item(child, &path, order)),
                    ),
            );
        }
        row
    }

    fn render_row(&self, row: &ReportRow, order: &mut u64) -> Div {
        let theme = &self.theme;
        let expanded = self.expanded.contains(&row.id);
        let is_active = self.selected_stone.as_deref() == Some(row.stone_id.as_str());
        let is_hovered = row_is_hovered(
            self.hovered_row.as_deref(),
            self.hovered_stone.as_deref(),
            &row.id,
            &row.stone_id,
        );
        let row_id = row.id.clone();
        let selector_id = row_id.clone();
        let stone_id = row.stone_id.clone();
        let click_panel = self.panel.clone();
        let hover_panel = self.panel.clone();
        let hover_stone = row.stone_id.clone();
        let hover_row_id = row.id.clone();
        let hover_enabled = self.report.stone_by_id(&row.stone_id).is_some();
        let stone_exists = hover_enabled;
        let stone_rows: Vec<String> = self
            .report
            .rows_for_stone(&row.stone_id)
            .map(|r| r.id.clone())
            .collect();

        let header = div()
            .id(SharedString::from(format!("context-entry-{row_id}")))
            .debug_selector(move || format!("context-entry-{selector_id}"))
            .w_full()
            .min_h(px(36.0))
            .px(px(6.0))
            .when(is_active || is_hovered, |el| {
                el.bg(theme.ink(if is_active { 0.035 } else { 0.02 }))
            })
            .hover(|style| style.bg(theme.ink(0.03)))
            .cursor_pointer()
            .on_hover(move |hovered: &bool, _, cx| {
                hover_panel.update(cx, |this, cx| {
                    if *hovered {
                        let next_stone = hover_enabled.then(|| hover_stone.clone());
                        if this.hovered_row.as_deref() != Some(hover_row_id.as_str())
                            || this.hovered_stone != next_stone
                            || this.hover_local.is_some()
                        {
                            this.hovered_row = Some(hover_row_id.clone());
                            this.hovered_stone = next_stone;
                            this.hover_local = None;
                            cx.notify();
                        }
                    } else if this.hovered_row.as_deref() == Some(hover_row_id.as_str()) {
                        this.hovered_row = None;
                        if this.hovered_stone.as_deref() == Some(hover_stone.as_str())
                            && this.hover_local.is_none()
                        {
                            this.hovered_stone = None;
                            this.hover_local = None;
                        }
                        cx.notify();
                    }
                });
            })
            .on_click(move |_, _, cx| {
                click_panel.update(cx, |this, cx| {
                    if this.expanded.insert(row_id.clone()) {
                        this.selected_stone = stone_exists.then_some(stone_id.clone());
                    } else {
                        this.expanded.remove(&row_id);
                        let any_open = stone_rows.iter().any(|id| this.expanded.contains(id));
                        if any_open {
                            this.selected_stone = stone_exists.then_some(stone_id.clone());
                        } else if this.selected_stone.as_deref() == Some(stone_id.as_str()) {
                            this.selected_stone = None;
                        }
                    }
                    cx.notify();
                });
            })
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(crate::icons::icon(row.icon).size(px(14.0)).text_color(
                        if is_active || is_hovered {
                            row.color
                        } else {
                            theme.text_muted
                        },
                    ))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(crate::typography::ui_rems(12.5))
                            .text_color(theme.text)
                            .child(row.title.clone()),
                    )
                    .children(row.sub.as_ref().map(|sub| {
                        div()
                            .flex_none()
                            .font_family(theme.font_mono.clone())
                            .text_size(crate::typography::ui_rems(10.5))
                            .text_color(theme.text_muted)
                            .child(sub.clone())
                    })),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .font_family(theme.font_mono.clone())
                            .text_size(crate::typography::ui_rems(12.0))
                            .text_color(theme.text)
                            .child(compact_tokens(row.estimated_tokens)),
                    )
                    .child(
                        div()
                            .min_w(px(36.0))
                            .text_right()
                            .font_family(theme.font_mono.clone())
                            .text_size(crate::typography::ui_rems(11.0))
                            .text_color(theme.text_muted)
                            .child(share_percent_label(
                                row.estimated_tokens,
                                self.report.entries_total,
                            )),
                    ),
            );

        let mut inner = div().w_full().flex().flex_col().child(header);

        if expanded && !row.content.is_empty() {
            let selector = row.content_selector.clone();
            let mut body = div()
                .w_full()
                .min_w_0()
                .px(px(11.0))
                .py(px(9.0))
                .rounded(px(Theme::CONTROL_RADIUS))
                .bg(theme.ink(0.035))
                .border_1()
                .border_color(theme.border)
                .font_family(theme.font_mono.clone())
                .text_size(crate::typography::ui_rems(11.5))
                .line_height(gpui::relative(1.5))
                .text_color(theme.text_muted)
                .child(ContextUsagePanel::selectable_text(
                    format!("{}-content", row.id),
                    &row.content,
                    order,
                    theme,
                ));
            if let Some(selector) = selector {
                body = body.debug_selector(move || selector);
            }
            inner = inner.child(
                div()
                    .w_full()
                    .min_w_0()
                    .pl(px(28.0))
                    .pr(px(6.0))
                    .pt(px(2.0))
                    .pb(px(8.0))
                    .child(body),
            );
        }

        if expanded && !row.children.is_empty() {
            inner = inner.child(
                div()
                    .w_full()
                    .pl(px(28.0))
                    .pr(px(6.0))
                    .pb(px(8.0))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .children(
                        row.children
                            .iter()
                            .map(|item| self.render_item(item, &row.id, order)),
                    ),
            );
        }
        div()
            .w_full()
            .border_b_1()
            .border_color(theme.ink(0.045))
            .flex()
            .flex_col()
            .child(inner)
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

pub(crate) fn spawn_watch(
    cx: &mut Context<AppState>,
    handle: EngineHandle,
    chat_id: String,
) -> Task<()> {
    cx.spawn(async move |this, cx| {
        loop {
            let result = handle
                .client()
                .subscribe_checked(
                    methods::WATCH_CHAT_USAGE,
                    serde_json::json!({"chatId": chat_id}),
                )
                .await;
            let unsupported = matches!(&result, Err(RpcError::UnknownMethod(_)));
            if let Ok(mut rx) = result {
                while let Some(value) = rx.recv().await {
                    let Ok(usage) = WatchCoordinator::decode::<ChatUsage>(value) else {
                        break;
                    };
                    if this
                        .update(cx, |state, cx| {
                            if state.selected_chat.as_deref() == Some(&chat_id) {
                                // A landed snapshot answers the pending
                                // preview request — the slot frees for the
                                // next one.
                                let snapshot_landed = usage.context.is_some();
                                state.chat_usage = Some(usage);
                                if snapshot_landed {
                                    state.context_preview_pending = None;
                                }
                                cx.notify();
                            }
                        })
                        .is_err()
                    {
                        return;
                    }
                }
            }
            if this
                .update(cx, |state, cx| {
                    if state.selected_chat.as_deref() == Some(&chat_id) {
                        state.chat_usage = None;
                        cx.notify();
                    }
                })
                .is_err()
                || unsupported
            {
                return;
            }
            cx.background_executor()
                .timer(WatchCoordinator::RETRY_DELAY)
                .await;
        }
    })
}

/// Ask the engine for the report's next-request Context preview — the shared
/// request path for the usage popover and the right-pane report tab.
///
/// One request per chat at a time: the pending marker keeps the two surfaces
/// from racing each other into duplicate preview builds (each one mounts
/// MCP). The unary reply doubles as the watch's fallback — if the frame
/// stream dropped the snapshot, it lands here instead, so the report never
/// parks on its preparing state; a failed reply frees the marker so the next
/// open retries.
pub(crate) async fn request_context_preview(
    state: gpui::WeakEntity<AppState>,
    cx: &mut gpui::AsyncApp,
) {
    let request = state
        .update(cx, |state, _| {
            let chat_id = state.selected_chat.clone()?;
            let engine = state.engine().cloned()?;
            let needed = state
                .chat_usage
                .as_ref()
                .and_then(|usage| usage.context.as_ref())
                .is_none()
                && state.context_preview_pending.as_deref() != Some(chat_id.as_str());
            needed.then(|| {
                state.context_preview_pending = Some(chat_id.clone());
                (chat_id, engine)
            })
        })
        .ok()
        .flatten();
    let Some((chat_id, engine)) = request else {
        return;
    };
    let reply = engine
        .client()
        .call(
            methods::PREVIEW_CHAT_CONTEXT,
            serde_json::json!({"chatId": chat_id}),
        )
        .await;
    match reply {
        Ok(value) => {
            let snapshot: Option<holt_proto::ChatContextSnapshot> =
                serde_json::from_value(value).ok();
            let _ = state.update(cx, |state, cx| {
                if state.selected_chat.as_deref() != Some(chat_id.as_str()) {
                    return;
                }
                state.context_preview_pending = None;
                // The watch normally lands the frame first; grafting only
                // matters when it dropped this snapshot — otherwise this is
                // a no-op.
                if let Some(snapshot) = snapshot
                    && state
                        .chat_usage
                        .as_ref()
                        .and_then(|usage| usage.context.as_ref())
                        .is_none()
                    && let Some(usage) = state.chat_usage.as_mut()
                {
                    usage.context = Some(Arc::new(snapshot));
                    cx.notify();
                }
            });
        }
        Err(error) => {
            tracing::warn!(%error, "context preview failed");
            // A failed preview frees the slot so the next open retries
            // instead of parking on the pending marker forever.
            let _ = state.update(cx, |state, _| {
                if state.context_preview_pending.as_deref() == Some(chat_id.as_str()) {
                    state.context_preview_pending = None;
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{StreamExt, channel::mpsc};
    use gpui::{Entity, TestAppContext};
    use holt_rpc::{RpcReply, RpcService, memory_client};
    use serde_json::{Value, json};
    use std::sync::{Arc, Mutex};

    fn frame(gross: u64, window: Option<u64>, estimated: bool) -> Value {
        json!({"gross":gross,"byKind":{"turn":{"input":40000,"output":2000,"cacheRead":3000,"cacheWrite":500}},
            "recordCount":3,"occupancy":{"tokens":40000,"contextWindow":window,"estimated":estimated}})
    }

    fn decode(value: Value) -> ChatUsage {
        WatchCoordinator::decode(value).unwrap()
    }

    #[test]
    fn occupancy_folds_the_frame_and_a_blank_frame_stays_empty() {
        let _locale = crate::i18n::tests::locale_lock();
        let usage = decode(json!({
            "occupancy": {"tokens": 700, "contextWindow": 1000, "estimated": false}
        }));
        let occupancy = occupancy_of(&usage);
        assert_eq!(occupancy.tokens, 700);
        assert_eq!(occupancy.window, Some(1000));
        assert!(!occupancy.estimated);
        assert!((occupancy.fraction() - 0.7).abs() < 1e-6);

        // A custom model's window is withheld: an empty ring arc rather than
        // a fabricated one.
        let unknown = Occupancy {
            window: None,
            ..occupancy
        };
        assert_eq!(unknown.fraction(), 0.0);

        // A blank frame yields no fraction and no NaN — the ring just stays
        // empty.
        let blank = occupancy_of(&ChatUsage::default());
        assert_eq!(
            blank,
            Occupancy {
                tokens: 0,
                window: None,
                estimated: false
            }
        );
        assert_eq!(blank.fraction(), 0.0);
    }

    #[test]
    fn estimated_mark_prefixes_estimated_occupancy_only() {
        assert_eq!(estimated_mark(true), "≈");
        assert_eq!(estimated_mark(false), "");
    }

    #[test]
    fn cache_hit_rate_reads_the_turn_records() {
        let _locale = crate::i18n::tests::locale_lock();
        // reads / (uncached input + reads); the write and the other kinds
        // stay out of both sides.
        let usage = decode(json!({
            "gross": 1000,
            "byKind": {
                "turn": {"input": 560, "output": 40, "cacheRead": 200, "cacheWrite": 100},
                "title": {"input": 1000, "output": 0}
            },
            "recordCount": 2
        }));
        let rate = cache_hit_rate(&usage).unwrap();
        assert!((rate - 200.0 / 760.0).abs() < 1e-9);

        // No turn records, or turns without prompt tokens — nothing to state.
        assert_eq!(cache_hit_rate(&ChatUsage::default()), None);
        let mut cold = ChatUsage::default();
        cold.by_kind
            .insert("turn".to_string(), holt_proto::ChatUsageTokens::default());
        assert_eq!(cache_hit_rate(&cold), None);
    }

    #[test]
    fn category_colors_stay_distinct_and_follow_appearance() {
        // The fixed hues stay pairwise distinct in both appearances.
        let keys = ["system", "tools", "rules", "skills", "mcp"];
        for theme in [Theme::dark(), Theme::light()] {
            let colors: Vec<Hsla> = keys.iter().map(|key| category_color(key, &theme)).collect();
            for (i, left) in colors.iter().enumerate() {
                for right in &colors[i + 1..] {
                    assert_ne!(left, right);
                }
            }
            assert_eq!(category_color("other", &theme), theme.text_faint);
        }
        assert_ne!(
            category_color("tools", &Theme::dark()),
            category_color("tools", &Theme::light())
        );
    }

    /// Conversation rides the selected accent (user request), so it asserts
    /// equality rather than a fixed hue. It coincides with a fixed hue when    /// the user picks the preset that hue is drawn from — Holt is tools'
    /// hue, Pink is mcp's — and that coincidence is the accepted trade. Every
    /// preset is checked: each of the two coincidences is asserted to be the
    /// only one for its preset, and every other preset keeps conversation
    /// distinct from all five fixed hues.
    #[test]
    fn conversation_follows_the_selected_accent() {
        for theme in [Theme::dark(), Theme::light()] {
            assert_eq!(category_color("conversation", &theme), theme.accent);
        }
        // `category_color` draws tools and mcp from these two presets.
        let coinciding = [(AccentColor::Holt, "tools"), (AccentColor::Pink, "mcp")];
        let keys = ["system", "tools", "rules", "skills", "mcp"];
        for accent in AccentColor::ALL {
            for theme in [
                Theme::dark_with_accent(accent),
                Theme::light_with_accent(accent),
            ] {
                let conversation = category_color("conversation", &theme);
                assert_eq!(conversation, theme.accent);
                let coincides: Vec<&str> = keys
                    .into_iter()
                    .filter(|key| category_color(key, &theme) == conversation)
                    .collect();
                let expected: Vec<&str> = coinciding
                    .into_iter()
                    .filter(|&(preset, _)| preset == accent)
                    .map(|(_, key)| key)
                    .collect();
                assert_eq!(coincides, expected, "{accent:?}");
            }
        }
    }

    /// Loaded and deferred MCP tools share one summary category and one
    /// position in the card's stacked bar.
    #[test]
    fn mcp_tokens_combine_loading_states() {
        let _locale = crate::i18n::tests::locale_lock();
        let usage = decode(json!({
            "gross": 0,
            "occupancy": {"tokens": 0, "contextWindow": null, "estimated": false},
            "context": {
                "model": "gpt-test",
                "preview": false,
                "entries": [{
                    "id": "mcp-0",
                    "kind": "mcpServer",
                    "name": "srv",
                    "content": "",
                    "estimatedTokens": 530,
                    "children": [
                        {"id": "mcp-0-tool-0", "kind": "tool", "name": "mcp__srv__echo", "content": "schema", "estimatedTokens": 500, "toolLoadingState": "loaded"},
                        {"id": "mcp-0-tool-1", "kind": "tool", "name": "mcp__srv__fail", "content": "catalog", "estimatedTokens": 30, "toolLoadingState": "deferred"}
                    ]
                }]
            }
        }));
        let categories = context_categories(&usage, &Theme::default());
        let keys: Vec<&str> = categories.iter().map(|category| category.key).collect();
        assert!(!categories.iter().any(|c| c.key == "mcp-deferred"));
        let mcp = categories.iter().find(|c| c.key == "mcp").unwrap();
        assert_eq!(mcp.tokens, 530);
        assert_eq!(mcp.label, t!("conversation_transcript.usage.category.mcp"));
        let skills = keys.iter().position(|key| *key == "skills").unwrap();
        let mcp_at = keys.iter().position(|key| *key == "mcp").unwrap();
        let conversation = keys.iter().position(|key| *key == "conversation").unwrap();
        assert!(skills < mcp_at && mcp_at < conversation);
    }

    /// A group with no loading states keeps the single MCP row and its old
    /// label.
    #[test]
    fn an_unclassified_mcp_group_keeps_one_mcp_row() {
        let _locale = crate::i18n::tests::locale_lock();
        let usage = decode(json!({
            "gross": 0,
            "occupancy": {"tokens": 0, "contextWindow": null, "estimated": false},
            "context": {
                "model": "gpt-test",
                "preview": false,
                "entries": [{
                    "id": "mcp-0",
                    "kind": "mcpServer",
                    "name": "srv",
                    "content": "",
                    "estimatedTokens": 70,
                    "children": [
                        {"id": "mcp-0-tool-0", "kind": "tool", "name": "mcp__srv__echo", "content": "schema", "estimatedTokens": 70}
                    ]
                }]
            }
        }));
        let categories = context_categories(&usage, &Theme::default());
        assert_eq!(categories.iter().filter(|c| c.key == "mcp").count(), 1);
        assert!(!categories.iter().any(|c| c.key == "mcp-deferred"));
        let mcp = categories.iter().find(|c| c.key == "mcp").unwrap();
        assert_eq!(mcp.tokens, 70);
        assert_eq!(mcp.label, t!("conversation_transcript.usage.category.mcp"));
    }

    /// A newer engine's unknown state decodes and counts as plain MCP — it
    /// never splits the row or fails the frame.
    #[test]
    fn an_unknown_loading_state_counts_as_plain_mcp() {
        let _locale = crate::i18n::tests::locale_lock();
        let usage = decode(json!({
            "gross": 10,
            "occupancy": {"tokens": 10, "contextWindow": null, "estimated": false},
            "context": {
                "model": "gpt-test",
                "preview": false,
                "entries": [{
                    "id": "mcp-0",
                    "kind": "mcpServer",
                    "name": "srv",
                    "content": "",
                    "estimatedTokens": 40,
                    "children": [
                        {"id": "mcp-0-tool-0", "kind": "tool", "name": "mcp__srv__echo", "content": "schema", "estimatedTokens": 40, "toolLoadingState": "someFutureState"}
                    ]
                }]
            }
        }));
        assert_eq!(usage.gross, 10, "the numbers survive the unknown state");
        let categories = context_categories(&usage, &Theme::default());
        assert!(!categories.iter().any(|c| c.key == "mcp-deferred"));
        assert_eq!(
            categories.iter().find(|c| c.key == "mcp").unwrap().tokens,
            40
        );
    }

    /// Unknown tokens in a mixed frame keep the whole MCP category generic;
    /// known states must not relabel them as loaded.
    #[test]
    fn a_mixed_unknown_loading_state_keeps_plain_mcp() {
        let _locale = crate::i18n::tests::locale_lock();
        let usage = decode(json!({
            "gross": 10,
            "occupancy": {"tokens": 10, "contextWindow": null, "estimated": false},
            "context": {
                "model": "gpt-test",
                "preview": false,
                "entries": [{
                    "id": "mcp-0",
                    "kind": "mcpServer",
                    "name": "srv",
                    "content": "",
                    "estimatedTokens": 570,
                    "children": [
                        {"id": "mcp-0-tool-0", "kind": "tool", "name": "mcp__srv__loaded", "content": "schema", "estimatedTokens": 500, "toolLoadingState": "loaded"},
                        {"id": "mcp-0-tool-1", "kind": "tool", "name": "mcp__srv__deferred", "content": "catalog", "estimatedTokens": 30, "toolLoadingState": "deferred"},
                        {"id": "mcp-0-tool-2", "kind": "tool", "name": "mcp__srv__future", "content": "schema", "estimatedTokens": 40, "toolLoadingState": "someFutureState"}
                    ]
                }]
            }
        }));
        let categories = context_categories(&usage, &Theme::default());
        assert!(!categories.iter().any(|c| c.key == "mcp-deferred"));
        let mcp = categories.iter().find(|c| c.key == "mcp").unwrap();
        assert_eq!(mcp.tokens, 570);
        assert_eq!(mcp.label, t!("conversation_transcript.usage.category.mcp"));
    }

    /// The MCP row reveals the first server's report section.
    #[test]
    fn the_mcp_row_reveals_the_first_server() {
        assert_eq!(category_section("mcp"), "mcp-0");
        assert_eq!(category_section("system"), "system");
    }

    /// The report's MCP tool rows name their loading state; an unclassified
    /// row carries no marker.
    #[test]
    fn mcp_report_rows_carry_their_loading_state() {
        let _locale = crate::i18n::tests::locale_lock();
        let snapshot = holt_proto::ChatContextSnapshot {
            model: "gpt-test".into(),
            cwd: None,
            preview: false,
            loading_mcp_servers: Vec::new(),
            entries: vec![holt_proto::ChatContextEntry {
                id: "mcp-0".into(),
                kind: holt_proto::ChatContextEntryKind::McpServer,
                name: Some("srv".into()),
                content: String::new(),
                estimated_tokens: 100,
                children: vec![
                    holt_proto::ChatContextEntry {
                        id: "mcp-0-tool-0".into(),
                        kind: holt_proto::ChatContextEntryKind::Tool,
                        name: Some("mcp__srv__echo".into()),
                        content: "schema".into(),
                        estimated_tokens: 60,
                        children: Vec::new(),
                        tool_loading_state: Some(holt_proto::ToolLoadingState::Loaded),
                    },
                    holt_proto::ChatContextEntry {
                        id: "mcp-0-tool-1".into(),
                        kind: holt_proto::ChatContextEntryKind::Tool,
                        name: Some("mcp__srv__fail".into()),
                        content: "catalog".into(),
                        estimated_tokens: 30,
                        children: Vec::new(),
                        tool_loading_state: Some(holt_proto::ToolLoadingState::Deferred),
                    },
                    holt_proto::ChatContextEntry {
                        id: "mcp-0-tool-2".into(),
                        kind: holt_proto::ChatContextEntryKind::Tool,
                        name: Some("mcp__srv__plain".into()),
                        content: "schema".into(),
                        estimated_tokens: 10,
                        children: Vec::new(),
                        tool_loading_state: None,
                    },
                ],
                tool_loading_state: None,
            }],
        };
        let report = ContextUsagePanel::build_report(
            &snapshot,
            &Occupancy {
                tokens: 100,
                window: None,
                estimated: false,
            },
            &KansoPalette::from_theme(&Theme::default()),
        );
        let group = report
            .groups
            .iter()
            .flat_map(|g| g.rows.iter())
            .find(|row| row.id == "mcp-0")
            .expect("the MCP row");
        assert_eq!(
            group.sub.as_deref(),
            Some(
                t!(
                    "conversation_transcript.usage.report.mcp_loaded_ratio",
                    loaded = 1,
                    total = 3
                )
                .as_ref()
            )
        );
        let children: Vec<(&str, Option<&str>)> = group
            .children
            .iter()
            .map(|item| {
                (
                    item.title.as_str(),
                    item.badge.as_ref().map(|(label, _)| label.as_str()),
                )
            })
            .collect();
        assert!(
            children.contains(&(
                "echo",
                Some(t!("conversation_transcript.usage.report.tool_loaded").as_ref())
            )),
            "{children:?}"
        );
        assert!(
            children.contains(&(
                "fail",
                Some(t!("conversation_transcript.usage.report.tool_deferred").as_ref())
            )),
            "{children:?}"
        );
        assert!(children.contains(&("plain", None)), "{children:?}");
    }

    /// The ring and the card both paint, at the geometry the bars claim:
    /// the arc is stroked in a paint pass and the bars only exist on a layout
    /// pass, so this is where a bad fraction, an unset theme global, or a bar
    /// that never measured would surface.
    #[gpui::test]
    fn the_ring_and_its_card_paint_their_bars(cx: &mut TestAppContext) {
        let _locale = crate::i18n::tests::locale_lock();
        cx.update(|cx| cx.set_global(Theme::default()));
        let mut usage = decode(json!({
            "gross": 1000,
            "byKind": {
                "turn": {"input": 560, "output": 40, "cacheRead": 200},
                "title": {"input": 160, "output": 40}
            },
            "recordCount": 3,
            "occupancy": {"tokens": 40000, "contextWindow": 1000000, "estimated": false}
        }));
        usage.context = Some(Arc::new(holt_proto::ChatContextSnapshot {
            model: "gpt-test".into(),
            cwd: None,
            preview: false,
            loading_mcp_servers: Vec::new(),
            entries: vec![
                holt_proto::ChatContextEntry {
                    id: "system".into(),
                    kind: holt_proto::ChatContextEntryKind::SystemPrompt,
                    name: None,
                    content: "system".into(),
                    estimated_tokens: 10000,
                    children: Vec::new(),
                    tool_loading_state: None,
                },
                holt_proto::ChatContextEntry {
                    id: "tools".into(),
                    kind: holt_proto::ChatContextEntryKind::ToolDefinitions,
                    name: None,
                    content: String::new(),
                    estimated_tokens: 10000,
                    children: Vec::new(),
                    tool_loading_state: None,
                },
                holt_proto::ChatContextEntry {
                    id: "message-0".into(),
                    kind: holt_proto::ChatContextEntryKind::UserMessage,
                    name: None,
                    content: "hello".into(),
                    estimated_tokens: 20000,
                    children: Vec::new(),
                    tool_loading_state: None,
                },
            ],
        }));
        let window = cx.add_window(|_, cx| UsagePreview::new(Some(usage), cx));
        let mut visual = gpui::VisualTestContext::from_window(*window, cx);

        let ring = visual.debug_bounds("chat-usage-ring").unwrap();
        assert_eq!((ring.size.width, ring.size.height), (px(20.0), px(20.0)));
        let card = visual.debug_bounds("chat-usage-card").unwrap();
        assert_eq!(card.size.width, px(CARD_WIDTH));

        let track = visual.debug_bounds("usage-context-track").unwrap();
        let fill = visual.debug_bounds("usage-context-fill").unwrap();
        assert_eq!(track.size.height, px(8.0));
        assert_close(fill.size.width / track.size.width, 0.04, "occupancy fill");

        let system_seg = visual
            .debug_bounds("usage-category-segment-system")
            .unwrap();
        let tools_seg = visual.debug_bounds("usage-category-segment-tools").unwrap();
        let conv_seg = visual
            .debug_bounds("usage-category-segment-conversation")
            .unwrap();
        assert_close(
            system_seg.size.width / fill.size.width,
            0.25,
            "system segment",
        );
        assert_close(
            tools_seg.size.width / fill.size.width,
            0.25,
            "tools segment",
        );
        assert_close(
            conv_seg.size.width / fill.size.width,
            0.50,
            "conversation segment",
        );

        assert!(visual.debug_bounds("usage-category-system").is_some());
        assert!(visual.debug_bounds("usage-category-tools").is_some());
        assert!(visual.debug_bounds("usage-category-rules").is_some());
        assert!(visual.debug_bounds("usage-category-skills").is_some());
        assert!(visual.debug_bounds("usage-category-mcp").is_some());
        assert!(visual.debug_bounds("usage-category-conversation").is_some());
    }

    /// Stateful MCP tools still paint one category and one stacked segment.
    #[gpui::test]
    fn the_mcp_category_paints_one_segment(cx: &mut TestAppContext) {
        let _locale = crate::i18n::tests::locale_lock();
        cx.update(|cx| cx.set_global(Theme::default()));
        let usage = decode(json!({
            "gross": 0,
            "occupancy": {"tokens": 100, "contextWindow": 1000000, "estimated": false},
            "context": {
                "model": "gpt-test",
                "preview": false,
                "entries": [{
                    "id": "mcp-0",
                    "kind": "mcpServer",
                    "name": "srv",
                    "content": "",
                    "estimatedTokens": 10000,
                    "children": [
                        {"id": "mcp-0-tool-0", "kind": "tool", "name": "mcp__srv__echo", "content": "schema", "estimatedTokens": 5000, "toolLoadingState": "loaded"},
                        {"id": "mcp-0-tool-1", "kind": "tool", "name": "mcp__srv__fail", "content": "catalog", "estimatedTokens": 5000, "toolLoadingState": "deferred"}
                    ]
                }]
            }
        }));
        let window = cx.add_window(|_, cx| UsagePreview::new(Some(usage), cx));
        let mut visual = gpui::VisualTestContext::from_window(*window, cx);
        assert!(visual.debug_bounds("usage-category-mcp").is_some());
        assert!(visual.debug_bounds("usage-category-mcp-deferred").is_none());
        assert!(
            visual
                .debug_bounds("usage-category-segment-mcp")
                .unwrap()
                .size
                .width
                > px(0.0)
        );
        assert!(
            visual
                .debug_bounds("usage-category-segment-mcp-deferred")
                .is_none()
        );
    }

    /// A fraction of a measured width, within a pixel of layout rounding.
    fn assert_close(measured: f32, expected: f32, what: &str) {
        assert!(
            (measured - expected).abs() < 0.02,
            "{what}: {measured} != {expected}"
        );
    }

    /// A chat with no frame yet (a fresh chat, an older engine) renders no
    /// trigger at all — never an empty ring claiming zero occupancy.
    #[gpui::test]
    fn a_chat_without_a_frame_has_no_ring(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_global(Theme::default()));
        let window = cx.add_window(|_, cx| UsagePreview::new(None, cx));
        let mut visual = gpui::VisualTestContext::from_window(*window, cx);
        assert!(visual.debug_bounds("chat-usage-ring").is_none());
    }

    /// The ring beside the card, both mounted in a real window.
    struct UsagePreview {
        usage: Option<ChatUsage>,
        pickers: Entity<Pickers>,
    }

    impl UsagePreview {
        fn new(usage: Option<ChatUsage>, cx: &mut Context<Self>) -> Self {
            let state = cx.new(|_| AppState::new());
            let pickers = cx.new(|cx| Pickers::new(state, cx));
            Self { usage, pickers }
        }
    }

    impl Render for UsagePreview {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let theme = Theme::of(cx).clone();
            let card = self
                .usage
                .as_ref()
                .map(|usage| card_content(usage, &theme).w(px(CARD_WIDTH)));
            let open = self.pickers.read(cx).context_usage_open();
            div()
                .flex()
                .items_center()
                .gap(px(4.0))
                .children(ring(self.usage.as_ref(), open, &theme, &self.pickers))
                .children(card)
        }
    }

    #[gpui::test]
    fn the_ring_click_pins_and_unpins_the_usage_popover(cx: &mut TestAppContext) {
        let _locale = crate::i18n::tests::locale_lock();
        cx.update(|cx| cx.set_global(Theme::default()));
        let window = cx.add_window(|_, cx| {
            UsagePreview::new(Some(decode(frame(780, Some(1_000_000), false))), cx)
        });
        let mut visual = gpui::VisualTestContext::from_window(*window, cx);
        let ring = visual.debug_bounds("chat-usage-ring").unwrap();
        visual.simulate_click(ring.center(), Default::default());
        window
            .update(cx, |preview, _, cx| {
                assert!(preview.pickers.read(cx).context_usage_open());
            })
            .unwrap();
        visual.simulate_click(ring.center(), Default::default());
        window
            .update(cx, |preview, _, cx| {
                assert!(!preview.pickers.read(cx).context_usage_open());
            })
            .unwrap();
    }

    #[test]
    fn the_context_report_distinguishes_preview_from_a_captured_request() {
        let _locale = crate::i18n::tests::locale_lock();
        let mut snapshot = holt_proto::ChatContextSnapshot {
            model: "gpt-test".into(),
            cwd: None,
            ..Default::default()
        };
        assert_eq!(
            ContextUsagePanel::request_badge(&snapshot),
            t!("conversation_transcript.usage.report.latest_badge")
        );
        snapshot.preview = true;
        assert_eq!(
            ContextUsagePanel::request_badge(&snapshot),
            t!("conversation_transcript.usage.report.next_badge")
        );
    }

    #[test]
    fn the_report_names_mcp_servers_and_skills_independently() {
        let _locale = crate::i18n::tests::locale_lock();
        let entry =
            |kind: holt_proto::ChatContextEntryKind, name: &str| holt_proto::ChatContextEntry {
                id: "entry".into(),
                kind,
                name: Some(name.into()),
                content: String::new(),
                estimated_tokens: 0,
                children: Vec::new(),
                tool_loading_state: None,
            };
        let mcp = entry(holt_proto::ChatContextEntryKind::McpServer, "figma");
        assert_eq!(ContextUsagePanel::entry_title(&mcp), "MCP · figma");
        let skill = entry(holt_proto::ChatContextEntryKind::Skill, "grill");
        assert_eq!(ContextUsagePanel::entry_title(&skill), "grill");
        let mut skills = entry(holt_proto::ChatContextEntryKind::Skills, "unused");
        skills.name = None;
        skills.children = vec![skill];
        assert_eq!(
            ContextUsagePanel::entry_title(&skills),
            t!("conversation_transcript.usage.report.skills", count = 1)
        );
    }

    /// An MCP bootstrap pair (a tool call and its result with no user message
    /// ahead of it) forms the conversation's pre-group. It must not eat
    /// "Turn 1": only real user messages advance the turn counter.
    #[test]
    fn a_bootstrap_pair_before_the_first_user_message_does_not_eat_turn_one() {
        let _locale = crate::i18n::tests::locale_lock();
        let message = |id: &str, kind: holt_proto::ChatContextEntryKind, content: &str| {
            holt_proto::ChatContextEntry {
                id: id.into(),
                kind,
                name: None,
                content: content.into(),
                estimated_tokens: 1,
                children: Vec::new(),
                tool_loading_state: None,
            }
        };
        use holt_proto::ChatContextEntryKind as Kind;
        let snapshot = holt_proto::ChatContextSnapshot {
            model: "gpt-test".into(),
            cwd: None,
            preview: false,
            loading_mcp_servers: Vec::new(),
            entries: vec![
                message("message-0", Kind::AssistantMessage, "bootstrap tool call"),
                message("message-1", Kind::ToolResult, "bootstrap tool result"),
                message("message-2", Kind::UserMessage, "first prompt"),
                message("message-3", Kind::AssistantMessage, "first answer"),
                message("message-4", Kind::UserMessage, "second prompt"),
            ],
        };
        let report = ContextUsagePanel::build_report(
            &snapshot,
            &Occupancy {
                tokens: 5,
                window: None,
                estimated: false,
            },
            &KansoPalette::from_theme(&Theme::default()),
        );
        let session = report
            .groups
            .iter()
            .find(|g| g.id == "session")
            .expect("the session group builds");
        let files = session
            .rows
            .iter()
            .find(|row| row.id == "files")
            .expect("tool results route to Files & Tools");
        assert_eq!(files.children.len(), 1);
        assert_eq!(files.children[0].id, "message-1");
        let dialogue = session
            .rows
            .iter()
            .find(|row| row.id == "dialogue")
            .expect("dialogue row builds");
        let titles: Vec<&str> = dialogue
            .children
            .iter()
            .map(|item| item.title.as_str())
            .collect();
        assert_eq!(
            titles[0],
            t!("conversation_transcript.usage.report.before_first_user_message"),
            "{titles:?}"
        );
        assert_eq!(
            titles[1],
            t!("conversation_transcript.usage.report.turn", index = 1),
            "the first real user message is Turn 1: {titles:?}"
        );
        assert_eq!(
            titles[2],
            t!("conversation_transcript.usage.report.turn", index = 2),
            "{titles:?}"
        );
    }

    /// A newer engine's entry kind must degrade to a generic report row —
    /// one unknown kind must never fail the whole frame's decode and take
    /// the usage numbers down with the report.
    #[test]
    fn an_unknown_entry_kind_degrades_to_a_generic_row_not_a_failed_frame() {
        let _locale = crate::i18n::tests::locale_lock();
        let usage = decode(json!({
            "gross": 100,
            "byKind": {"turn": {"input": 100}},
            "recordCount": 1,
            "occupancy": {"tokens": 100, "contextWindow": 1000, "estimated": false},
            "context": {
                "model": "gpt-test",
                "preview": false,
                "entries": [
                    {
                        "id": "future",
                        "kind": "someFutureKind",
                        "name": "future entry",
                        "content": "opaque",
                        "estimatedTokens": 5
                    }
                ]
            }
        }));
        assert_eq!(usage.gross, 100, "the numbers survive the unknown kind");
        let snapshot = usage.context.as_ref().unwrap();
        assert_eq!(
            snapshot.entries[0].kind,
            holt_proto::ChatContextEntryKind::Unknown
        );
        // The report shows the entry by its carried name instead of dropping
        // it — under Session -> Dialogue, inside the pre-first-user-message group.
        let report = ContextUsagePanel::build_report(
            snapshot,
            &Occupancy {
                tokens: 100,
                window: Some(1000),
                estimated: false,
            },
            &KansoPalette::from_theme(&Theme::default()),
        );
        let dialogue = report
            .groups
            .iter()
            .flat_map(|g| g.rows.iter())
            .find(|row| row.id == "dialogue")
            .expect("the dialogue row builds");
        let leaves: Vec<&str> = dialogue
            .children
            .iter()
            .flat_map(|group| group.children.iter())
            .map(|item| item.title.as_str())
            .collect();
        assert!(leaves.contains(&"future entry"), "{leaves:?}");
    }

    #[test]
    fn the_summary_names_the_checkout_and_prints_occupancy() {
        let _locale = crate::i18n::tests::locale_lock();
        assert_eq!(
            checkout_label(Some("/work/holt/"), Some("main")),
            "holt · main"
        );
        assert_eq!(checkout_label(Some("/work/holt"), None), "holt");
        assert_eq!(
            checkout_label(None, None),
            t!("conversation_transcript.usage.report.no_repo")
        );

        let measured = Occupancy {
            tokens: 18_164,
            window: Some(272_000),
            estimated: false,
        };
        let (pct, line) = summary_occupancy_line(&measured, Some(0.988));
        assert_eq!(pct.as_deref(), Some("6.7%"));
        assert_eq!(
            line,
            t!(
                "conversation_transcript.usage.report.occupancy_with_cache",
                occupancy = t!(
                    "conversation_transcript.usage.report.occupancy_with_window",
                    used = "18.2k",
                    window = "272k"
                ),
                cache = "98.8%"
            )
        );
        let estimated = Occupancy {
            estimated: true,
            ..measured
        };
        let (est_pct, est_line) = summary_occupancy_line(&estimated, None);
        assert_eq!(est_pct.as_deref(), Some("≈6.7%"));
        assert_eq!(
            est_line,
            t!(
                "conversation_transcript.usage.report.occupancy_with_window",
                used = "≈18.2k",
                window = "272k"
            )
        );
        let unknown = Occupancy {
            window: None,
            ..measured
        };
        let (unk_pct, unk_line) = summary_occupancy_line(&unknown, None);
        assert!(unk_pct.is_none());
        assert_eq!(
            unk_line,
            t!(
                "conversation_transcript.usage.tokens_only",
                tokens = "18.2k"
            )
        );
    }

    #[test]
    fn the_garden_splits_session_tools_aggregates_rules_and_caps_free() {
        use holt_proto::ChatContextEntryKind as Kind;
        let _locale = crate::i18n::tests::locale_lock();
        let entry =
            |id: &str, kind: Kind, name: Option<&str>, tokens: u64| holt_proto::ChatContextEntry {
                id: id.into(),
                kind,
                name: name.map(str::to_string),
                content: "body".into(),
                estimated_tokens: tokens,
                children: Vec::new(),
                tool_loading_state: None,
            };
        let snapshot = holt_proto::ChatContextSnapshot {
            model: "gpt-test".into(),
            cwd: Some("/workspace".into()),
            preview: false,
            loading_mcp_servers: Vec::new(),
            entries: vec![
                entry("system", Kind::SystemPrompt, None, 1_500),
                entry(
                    "rule-0",
                    Kind::ProjectInstructions,
                    Some("/workspace/AGENTS.md"),
                    500,
                ),
                entry("msg-bash", Kind::ToolResult, Some("bash"), 50_000),
                entry("msg-read", Kind::ToolResult, Some("read"), 12_000),
                entry("msg-user", Kind::UserMessage, None, 4_000),
            ],
        };
        let palette = KansoPalette::from_theme(&Theme::default());
        let with_window = ContextUsagePanel::build_report(
            &snapshot,
            &Occupancy {
                tokens: 68_000,
                window: Some(1_000_000),
                estimated: false,
            },
            &palette,
        );
        let stone_ids: Vec<&str> = with_window.stones.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(
            stone_ids,
            vec!["shell", "files", "dialogue", "sys_rules", "free"]
        );
        let sys_rules = with_window
            .stone_by_id("sys_rules")
            .expect("sys_rules stone");
        assert_eq!(sys_rules.tokens, 2_000);
        let free = with_window.stone_by_id("free").expect("free stone");
        assert_eq!(free.tokens, 932_000);
        // Free headroom is visually capped (around <= 17% of chart area).
        let used_weight: f32 = with_window
            .stones
            .iter()
            .filter(|s| !s.is_free)
            .map(|s| s.visual_weight)
            .sum();
        let free_share = free.visual_weight / (used_weight + free.visual_weight);
        assert!(free_share <= 0.18, "free_share={free_share}");

        // Session rows sort descending by tokens (Shell 50k > Files 12k > Dialogue 4k).
        let session_ids: Vec<&str> = with_window.groups[0]
            .rows
            .iter()
            .map(|r| r.id.as_str())
            .collect();
        assert_eq!(session_ids, vec!["shell", "files", "dialogue"]);

        // Without a known window, no Free stone is emitted.
        let without_window = ContextUsagePanel::build_report(
            &snapshot,
            &Occupancy {
                tokens: 68_000,
                window: None,
                estimated: false,
            },
            &palette,
        );
        assert!(without_window.stone_by_id("free").is_none());
    }

    /// The classification compares engine-side strings only: a rule off the
    /// cwd's ancestor chain is user-level even when the UI machine's `HOME`
    /// says nothing about the engine's paths (a remote engine's `/home/...`
    /// must not be judged by the local `$HOME`).
    #[test]
    fn rules_off_the_cwd_chain_are_user_rules_regardless_of_the_local_home() {
        assert!(is_user_rule_path(
            "/remote/home/dev/.claude/CLAUDE.md",
            Some("/remote/work/project")
        ));
        // The same path ON the chain (an AGENTS.md the walk picked up above
        // the chat's folder) stays a project rule.
        assert!(!is_user_rule_path(
            "/remote/home/AGENTS.md",
            Some("/remote/home/work/project")
        ));
        // A walk-less chat keeps the project grouping.
        assert!(!is_user_rule_path("/repo/AGENTS.md", None));
    }

    #[gpui::test]
    fn the_context_report_expands_prompt_tools_and_history(cx: &mut TestAppContext) {
        let _locale = crate::i18n::tests::locale_lock();
        cx.update(|cx| cx.set_global(Theme::default()));
        let state = cx.new(|_| AppState::new());
        state.update(cx, |state, cx| {
            state.chat_usage = Some(ChatUsage {
                context: Some(Arc::new(holt_proto::ChatContextSnapshot {
                    model: "gpt-test".into(),
                    cwd: None,
                    preview: false,
                    loading_mcp_servers: Vec::new(),
                    entries: vec![
                        holt_proto::ChatContextEntry {
                            id: "system".into(),
                            kind: holt_proto::ChatContextEntryKind::SystemPrompt,
                            name: None,
                            content: "actual system text".into(),
                            estimated_tokens: 20,
                            children: Vec::new(),
                            tool_loading_state: None,
                        },
                        holt_proto::ChatContextEntry {
                            id: "project-instructions-0".into(),
                            kind: holt_proto::ChatContextEntryKind::ProjectInstructions,
                            name: Some("/workspace/AGENTS.md".into()),
                            content: "project rules body".into(),
                            estimated_tokens: 5,
                            children: Vec::new(),
                            tool_loading_state: None,
                        },
                        holt_proto::ChatContextEntry {
                            id: "tools".into(),
                            kind: holt_proto::ChatContextEntryKind::ToolDefinitions,
                            name: None,
                            content: String::new(),
                            estimated_tokens: 5,
                            children: vec![holt_proto::ChatContextEntry {
                                id: "tool-0".into(),
                                kind: holt_proto::ChatContextEntryKind::Tool,
                                name: Some("read".into()),
                                content: "actual read schema".into(),
                                estimated_tokens: 5,
                                children: Vec::new(),
                                tool_loading_state: None,
                            }],
                            tool_loading_state: None,
                        },
                        holt_proto::ChatContextEntry {
                            id: "message-0".into(),
                            kind: holt_proto::ChatContextEntryKind::UserMessage,
                            name: None,
                            content: "actual user text".into(),
                            estimated_tokens: 3,
                            children: Vec::new(),
                            tool_loading_state: None,
                        },
                        holt_proto::ChatContextEntry {
                            id: "message-1".into(),
                            kind: holt_proto::ChatContextEntryKind::AssistantMessage,
                            name: None,
                            content: "actual assistant text".into(),
                            estimated_tokens: 4,
                            children: Vec::new(),
                            tool_loading_state: None,
                        },
                    ],
                })),
                ..Default::default()
            });
            cx.notify();
        });
        let window = cx.add_window({
            let state = state.clone();
            move |_, cx| ContextUsagePanel::new(state, cx)
        });
        let mut visual = gpui::VisualTestContext::from_window(*window, cx);
        visual.simulate_resize(gpui::size(px(1920.0), px(1600.0)));
        window
            .update(cx, |panel, _, _| {
                let snapshot = panel.snapshot.as_ref().expect("snapshot");
                let palette = KansoPalette::from_theme(&Theme::default());
                let report = ContextUsagePanel::build_report(snapshot, &panel.occupancy, &palette);
                assert!(
                    !report
                        .groups
                        .iter()
                        .flat_map(|g| g.rows.iter())
                        .any(|row| row.id == "project-instructions-0"),
                    "rules must render only inside their aggregated row"
                );
                let system = report
                    .groups
                    .iter()
                    .flat_map(|g| g.rows.iter())
                    .find(|row| row.id == "system")
                    .expect("system row");
                assert_eq!(system.content, snapshot.entries[0].content);
            })
            .unwrap();
        // Rows start collapsed at rest beneath the Kanso garden and Session /
        // Setup & rules groups; nothing leaks out until clicked.
        assert!(visual.debug_bounds("context-usage-garden").is_some());
        assert!(visual.debug_bounds("context-usage-group-session").is_some());
        assert!(visual.debug_bounds("context-usage-group-setup").is_some());
        assert!(visual.debug_bounds("context-entry-system").is_some());
        assert!(visual.debug_bounds("context-entry-tools").is_some());
        assert!(visual.debug_bounds("context-entry-rules").is_some());
        assert!(visual.debug_bounds("context-entry-dialogue").is_some());
        assert!(visual.debug_bounds("context-content-system").is_none());
        assert!(visual.debug_bounds("context-entry-tool-0").is_none());
        assert!(visual.debug_bounds("context-entry-rule-project").is_none());
        assert!(
            visual
                .debug_bounds("context-entry-turn-message-0")
                .is_none()
        );
        assert!(visual.debug_bounds("context-entry-message-0").is_none());
        assert!(visual.debug_bounds("context-content-tool-0").is_none());
        assert!(visual.debug_bounds("context-content-message-0").is_none());

        // Clicking a top-level row toggles it open and closed.
        let system = visual.debug_bounds("context-entry-system").unwrap();
        visual.simulate_click(system.center(), Default::default());
        assert!(visual.debug_bounds("context-content-system").is_some());
        visual.simulate_click(system.center(), Default::default());
        assert!(visual.debug_bounds("context-content-system").is_none());

        // Clicking a stone on the Voronoi garden selects it and toggles its
        // synchronized row below.
        let dialogue_pt = cx.read(|cx| {
            let panel = window.read(cx).unwrap();
            let bounds = panel.garden_bounds.get();
            let cache = panel.voronoi_cache.borrow();
            let cell = cache
                .as_ref()
                .expect("painted Voronoi cache")
                .cells
                .iter()
                .find(|c| c.id == "dialogue")
                .expect("dialogue stone");
            point(
                bounds.origin.x + px(cell.centroid.0),
                bounds.origin.y + px(cell.centroid.1),
            )
        });
        visual.simulate_click(dialogue_pt, Default::default());
        assert_eq!(
            cx.read(|cx| window.read(cx).unwrap().selected_stone.clone()),
            Some("dialogue".to_string())
        );
        assert!(
            visual
                .debug_bounds("context-entry-turn-message-0")
                .is_some()
        );
        visual.simulate_click(dialogue_pt, Default::default());
        assert_eq!(
            cx.read(|cx| window.read(cx).unwrap().selected_stone.clone()),
            None
        );
        assert!(
            visual
                .debug_bounds("context-entry-turn-message-0")
                .is_none()
        );

        // Expanding Tools -> child item reveals the tool schema.
        let tools = visual.debug_bounds("context-entry-tools").unwrap();
        visual.simulate_click(tools.center(), Default::default());
        let tool = visual.debug_bounds("context-entry-tool-0").unwrap();
        visual.simulate_click(tool.center(), Default::default());
        assert!(visual.debug_bounds("context-content-tool-0").is_some());

        // Expanding Rules -> child item reveals the project rule body.
        let rules = visual.debug_bounds("context-entry-rules").unwrap();
        visual.simulate_click(rules.center(), Default::default());
        let rule = visual.debug_bounds("context-entry-rule-project").unwrap();
        visual.simulate_click(rule.center(), Default::default());
        assert!(
            visual
                .debug_bounds("context-content-rule-project")
                .is_some()
        );

        // Expanding Dialogue -> Turn -> message reveals the message body.
        let dialogue = visual.debug_bounds("context-entry-dialogue").unwrap();
        visual.simulate_click(dialogue.center(), Default::default());
        let turn = visual.debug_bounds("context-entry-turn-message-0").unwrap();
        visual.simulate_click(turn.center(), Default::default());
        assert!(visual.debug_bounds("context-entry-message-0").is_some());
        assert!(visual.debug_bounds("context-entry-message-1").is_some());

        let message = visual.debug_bounds("context-entry-message-0").unwrap();
        visual.simulate_click(message.center(), Default::default());
        assert!(visual.debug_bounds("context-content-message-0").is_some());

        // Switching down to the 520px narrow pane preserves both garden and rows.
        visual.simulate_resize(gpui::size(px(520.0), px(800.0)));
        assert!(visual.debug_bounds("context-usage-garden").is_some());
        assert!(visual.debug_bounds("context-entry-dialogue").is_some());
    }

    #[gpui::test]
    fn a_reveal_expands_the_section_and_hands_the_scroll_target_over(cx: &mut TestAppContext) {
        let _locale = crate::i18n::tests::locale_lock();
        cx.update(|cx| cx.set_global(Theme::default()));
        let state = cx.new(|_| AppState::new());
        state.update(cx, |state, cx| {
            state.chat_usage = Some(ChatUsage {
                context: Some(Arc::new(holt_proto::ChatContextSnapshot {
                    model: "gpt-test".into(),
                    cwd: None,
                    preview: false,
                    loading_mcp_servers: Vec::new(),
                    entries: vec![
                        holt_proto::ChatContextEntry {
                            id: "system".into(),
                            kind: holt_proto::ChatContextEntryKind::SystemPrompt,
                            name: None,
                            content: "system body".into(),
                            estimated_tokens: 2,
                            children: Vec::new(),
                            tool_loading_state: None,
                        },
                        holt_proto::ChatContextEntry {
                            id: "message-0".into(),
                            kind: holt_proto::ChatContextEntryKind::UserMessage,
                            name: None,
                            content: "user text".into(),
                            estimated_tokens: 3,
                            children: Vec::new(),
                            tool_loading_state: None,
                        },
                    ],
                })),
                ..Default::default()
            });
            cx.notify();
        });
        let window = cx.add_window({
            let state = state.clone();
            move |_, cx| ContextUsagePanel::new(state, cx)
        });
        let mut visual = gpui::VisualTestContext::from_window(*window, cx);
        // Rows start collapsed at rest so revealing `"conversation"` expands
        // the `dialogue` row and spends the pending scroll target.
        assert!(
            visual
                .debug_bounds("context-entry-turn-message-0")
                .is_none()
        );

        window
            .update(cx, |panel, _, cx| {
                panel.reveal_section("conversation", cx);
                assert!(panel.pending_reveal.is_some());
            })
            .unwrap();
        cx.run_until_parked();
        assert!(
            visual
                .debug_bounds("context-entry-turn-message-0")
                .is_some()
        );
        let revealed = cx.read(|cx| window.read(cx).unwrap().pending_reveal.clone());
        assert!(revealed.is_none());

        // A section the snapshot lacks keeps its reveal queued until it shows
        // up (the preview may still be loading).
        window
            .update(cx, |panel, _, cx| panel.reveal_section("mcp-0", cx))
            .unwrap();
        cx.run_until_parked();
        let (pending, expanded) = cx.read(|cx| {
            let panel = window.read(cx).unwrap();
            (
                panel.pending_reveal.clone(),
                panel.expanded.contains("mcp-0"),
            )
        });
        assert_eq!(pending.as_deref(), Some("mcp-0"));
        assert!(expanded);
    }

    #[derive(Default)]
    struct FakeEngine {
        watches: Mutex<Vec<(String, mpsc::UnboundedSender<Value>)>>,
    }

    #[async_trait::async_trait]
    impl RpcService for FakeEngine {
        async fn handle(&self, method: &str, params: Value) -> Result<RpcReply, RpcError> {
            if method == methods::WATCH_CHAT_USAGE {
                let id = params["chatId"].as_str().unwrap().to_string();
                if id == "old-engine" {
                    return Err(RpcError::UnknownMethod(method.into()));
                }
                let (tx, rx) = mpsc::unbounded();
                tx.unbounded_send(frame(412000, Some(1000000), true))
                    .unwrap();
                self.watches.lock().unwrap().push((id, tx));
                return Ok(RpcReply::Stream(rx.boxed()));
            }
            Ok(RpcReply::Stream(futures::stream::pending().boxed()))
        }
    }

    fn pump(runtime: &tokio::runtime::Runtime, cx: &TestAppContext) {
        for _ in 0..20 {
            runtime.block_on(async { tokio::task::yield_now().await });
            cx.run_until_parked();
        }
    }

    fn displayed_occupancy(state: &Entity<AppState>, cx: &TestAppContext) -> Option<Occupancy> {
        cx.read(|cx| state.read(cx).chat_usage.as_ref().map(occupancy_of))
    }

    #[gpui::test]
    fn selected_usage_updates_switches_and_hides_on_version_skew(cx: &mut TestAppContext) {
        let _locale = crate::i18n::tests::locale_lock();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let engine = Arc::new(FakeEngine::default());
        let client = {
            let _enter = runtime.enter();
            memory_client(engine.clone())
        };
        let state = cx.new(|_| AppState::new());
        state.update(cx, |state, cx| {
            state.attach_test_engine(client, cx);
            state.select_chat(Some("a".into()), cx);
        });
        pump(&runtime, cx);
        let first = displayed_occupancy(&state, cx).unwrap();
        assert_eq!(first.tokens, 40_000);
        assert_eq!(first.window, Some(1_000_000));
        assert!(first.estimated);
        engine.watches.lock().unwrap()[0]
            .1
            .unbounded_send(frame(824000, None, false))
            .unwrap();
        pump(&runtime, cx);
        // The unknown window drops the percentage and the ring's arc with it.
        let unknown = displayed_occupancy(&state, cx).unwrap();
        assert_eq!(unknown.window, None);
        assert!(!unknown.estimated);
        assert_eq!(unknown.fraction(), 0.0);

        state.update(cx, |state, cx| state.select_chat(Some("b".into()), cx));
        assert!(displayed_occupancy(&state, cx).is_none());
        pump(&runtime, cx);
        assert!(engine.watches.lock().unwrap()[0].1.is_closed());
        assert_eq!(engine.watches.lock().unwrap()[1].0, "b");
        let next = displayed_occupancy(&state, cx).unwrap();
        assert_eq!(next.tokens, 40_000);
        assert_eq!(next.window, Some(1_000_000));
        assert!(next.estimated);

        state.update(cx, |state, cx| {
            state.select_chat(Some("old-engine".into()), cx)
        });
        pump(&runtime, cx);
        assert!(displayed_occupancy(&state, cx).is_none());
        state.update(cx, |state, cx| state.select_chat(None, cx));
        pump(&runtime, cx);
        assert!(displayed_occupancy(&state, cx).is_none());
    }

    /// The two report surfaces — the usage popover and the right-pane tab —
    /// can both ask for a next-request preview while the first is still
    /// building. One request per chat at a time; and the unary reply doubles
    /// as the watch's fallback, landing the snapshot when the frame stream
    /// never carried it.
    #[gpui::test]
    fn preview_requests_dedup_per_chat_and_the_reply_lands_when_the_watch_did_not(
        cx: &mut TestAppContext,
    ) {
        /// `WATCH_CHAT_USAGE` serves frames without a context (the sender
        /// stays alive so the stream does not close); the preview blocks
        /// until the test releases it, recording one channel per call.
        struct GateEngine {
            watches: Mutex<Vec<mpsc::UnboundedSender<Value>>>,
            previews: Mutex<Vec<tokio::sync::oneshot::Sender<Value>>>,
        }
        #[async_trait::async_trait]
        impl RpcService for GateEngine {
            async fn handle(&self, method: &str, _: Value) -> Result<RpcReply, RpcError> {
                if method == methods::WATCH_CHAT_USAGE {
                    let (tx, rx) = mpsc::unbounded();
                    tx.unbounded_send(frame(412000, Some(1000000), true))
                        .unwrap();
                    self.watches.lock().unwrap().push(tx);
                    return Ok(RpcReply::Stream(rx.boxed()));
                }
                if method == methods::PREVIEW_CHAT_CONTEXT {
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    self.previews.lock().unwrap().push(tx);
                    let reply = rx
                        .await
                        .map_err(|_| RpcError::Failed("preview gate dropped".into()))?;
                    return Ok(RpcReply::Value(reply));
                }
                Ok(RpcReply::Stream(futures::stream::pending().boxed()))
            }
        }

        let ask = |state: &Entity<AppState>, cx: &mut TestAppContext| {
            state.update(cx, |_, cx| {
                cx.spawn(async move |this, cx| request_context_preview(this, cx).await)
                    .detach();
            });
        };

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let engine = Arc::new(GateEngine {
            watches: Mutex::new(Vec::new()),
            previews: Mutex::new(Vec::new()),
        });
        let client = {
            let _enter = runtime.enter();
            memory_client(engine.clone())
        };
        let state = cx.new(|_| AppState::new());
        state.update(cx, |state, cx| {
            state.attach_test_engine(client, cx);
            state.select_chat(Some("a".into()), cx);
        });
        pump(&runtime, cx);

        // The popover's ask: one preview starts and parks on the gate.
        ask(&state, cx);
        pump(&runtime, cx);
        assert_eq!(engine.previews.lock().unwrap().len(), 1);
        assert_eq!(
            cx.read(|cx| state.read(cx).context_preview_pending.clone()),
            Some("a".to_string())
        );

        // The report tab's ask while the first is still in flight: deduped
        // by the pending marker — no second build.
        ask(&state, cx);
        pump(&runtime, cx);
        assert_eq!(
            engine.previews.lock().unwrap().len(),
            1,
            "an in-flight preview absorbs the second surface's ask"
        );

        // The reply lands even though the watch's frames never carried a
        // context: the graft is the stream's fallback.
        let gate = engine.previews.lock().unwrap().remove(0);
        gate.send(json!({
            "model": "gpt-gated",
            "preview": true,
            "entries": [],
            "loadingMcpServers": [],
        }))
        .unwrap();
        pump(&runtime, cx);
        cx.read(|cx| {
            let state = state.read(cx);
            assert_eq!(state.context_preview_pending, None);
            let usage = state.chat_usage.as_ref().unwrap();
            let snapshot = usage.context.as_ref().unwrap();
            assert_eq!(snapshot.model, "gpt-gated");
            assert!(snapshot.preview);
        });

        // A landed snapshot answers the next ask: still no second build (the
        // one recorded call was already consumed above).
        ask(&state, cx);
        pump(&runtime, cx);
        assert!(
            engine.previews.lock().unwrap().is_empty(),
            "a landed snapshot answers the next ask without a new build"
        );
    }

    #[gpui::test]
    fn scripted_engine_totals_reach_the_selected_ring(cx: &mut TestAppContext) {
        let _locale = crate::i18n::tests::locale_lock();
        use crate::engine_fixture::{self, Fixture, ScriptedProvider, ScriptedReply};
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let fixture = Fixture::new();
        let provider = ScriptedProvider::new(vec![ScriptedReply::text("done")]).with_usage(
            holt_core::ai::types::Usage {
                input: 700,
                output: 70,
                cache_read: 7,
                cache_write: 3,
                total_tokens: 780,
                ..Default::default()
            },
        );
        let engine = Arc::new(fixture.engine(&provider));
        runtime.block_on(engine_fixture::setup_chat(&engine, "chat-1"));
        let client = {
            let _enter = runtime.enter();
            memory_client(engine.clone())
        };
        let state = cx.new(|_| AppState::new());
        state.update(cx, |state, cx| state.attach_test_engine(client, cx));
        pump(&runtime, cx);
        state.update(cx, |state, cx| state.select_chat(Some("chat-1".into()), cx));
        pump(&runtime, cx);
        runtime.block_on(async {
            let RpcReply::Stream(mut events) = engine
                .handle(methods::WATCH_TURN_TERMINAL_EVENTS, json!({}))
                .await
                .unwrap()
            else {
                panic!("missing events")
            };
            engine_fixture::run_prompt(&engine, "chat-1", &fixture.cwd(), "hello").await;
            engine_fixture::next_frame(&mut events).await;
        });
        pump(&runtime, cx);
        let snapshot = runtime.block_on(async {
            let RpcReply::Stream(mut stream) = engine
                .handle(methods::WATCH_CHAT_USAGE, json!({"chatId":"chat-1"}))
                .await
                .unwrap()
            else {
                panic!("missing usage watch")
            };
            engine_fixture::next_frame(&mut stream).await
        });
        pump(&runtime, cx);
        cx.read(|cx| {
            let usage = state.read(cx).chat_usage.as_ref().unwrap();
            // The UI holds exactly the engine's frame — it must not
            // recalculate occupancy from totals or the model picker — and
            // prints it with no re-derivation of its own.
            let engine_frame: ChatUsage = serde_json::from_value(snapshot.clone()).unwrap();
            assert_eq!(usage, &engine_frame);
            // Pinned end to end: gross 700 + 70 + 7 + 3 with one record, and
            // the occupancy the main run's own request input plus both cache
            // fields (700 + 7 + 3).
            assert_eq!(usage.gross, 780);
            assert_eq!(usage.record_count, 1);
            let occupancy = occupancy_of(usage);
            assert_eq!(occupancy.tokens, 710);
            assert!(!occupancy.estimated);
            // Prompt 700 + 7 read + 3 written; only the reads hit.
            let turn = &usage.by_kind["turn"];
            assert_eq!(turn.input + turn.cache_read + turn.cache_write, 710);
            assert_eq!(turn.cache_read, 7);
            assert_eq!(turn.cache_write, 3);
            // Run acceptance stores the request's model on the chat, so a
            // settled queue divides by that model's catalog window — 272k for
            // this one. The UI's job is to print what the frame carries; the
            // catalog number itself is the engine's to know.
            let window = occupancy.window.unwrap();
            assert!(window > 0);
            assert!((occupancy.fraction() - 710.0 / window as f32).abs() < 1e-6);
        });
    }

    /// After an explicit Workflow Turn settles with an empty queue, the UI
    /// keeps the actual request snapshot rather than replacing it with a
    /// next-request preview. The following ordinary Turn replaces it with a
    /// new actual snapshot whose tool set no longer contains Workflow.
    #[gpui::test]
    fn actual_workflow_snapshot_is_not_replaced_by_an_empty_queue_preview(cx: &mut TestAppContext) {
        fn has_workflow(snapshot: &holt_proto::ChatContextSnapshot) -> bool {
            snapshot.entries.iter().any(|entry| {
                entry
                    .children
                    .iter()
                    .any(|tool| tool.name.as_deref() == Some("Workflow"))
            })
        }

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let fixture = crate::engine_fixture::Fixture::new();
        let provider = crate::engine_fixture::ScriptedProvider::new(vec![
            crate::engine_fixture::ScriptedReply::text("workflow done"),
            crate::engine_fixture::ScriptedReply::text("ordinary done"),
        ]);
        let engine = Arc::new(fixture.engine(&provider));
        runtime.block_on(crate::engine_fixture::setup_chat(&engine, "chat-1"));
        let client = {
            let _enter = runtime.enter();
            memory_client(engine.clone())
        };
        let state = cx.new(|_| AppState::new());
        state.update(cx, |state, cx| {
            state.attach_test_engine(client, cx);
            state.select_chat(Some("chat-1".into()), cx);
        });
        pump(&runtime, cx);

        let mut events = runtime.block_on(async {
            let RpcReply::Stream(events) = engine
                .handle(methods::WATCH_TURN_TERMINAL_EVENTS, json!({}))
                .await
                .unwrap()
            else {
                panic!("missing terminal events");
            };
            events
        });
        runtime.block_on(crate::engine_fixture::run_workflow_prompt(
            &engine,
            "chat-1",
            &fixture.cwd(),
            "audit the repo",
        ));
        runtime.block_on(crate::engine_fixture::next_frame(&mut events));
        pump(&runtime, cx);
        cx.read(|cx| {
            let snapshot = state
                .read(cx)
                .chat_usage
                .as_ref()
                .and_then(|usage| usage.context.clone())
                .expect("actual Workflow snapshot");
            assert!(!snapshot.preview);
            assert!(has_workflow(&snapshot));
        });

        // The queue is empty now. Asking for a preview must not replace the
        // retained actual report; PreviewChatContext is only for no snapshot.
        state.update(cx, |_, cx| {
            cx.spawn(async move |this, cx| request_context_preview(this, cx).await)
                .detach();
        });
        pump(&runtime, cx);
        cx.read(|cx| {
            let state = state.read(cx);
            let snapshot = state
                .chat_usage
                .as_ref()
                .and_then(|usage| usage.context.clone())
                .expect("retained actual Workflow snapshot");
            assert!(!snapshot.preview);
            assert!(has_workflow(&snapshot));
            assert_eq!(state.context_preview_pending, None);
        });

        runtime.block_on(crate::engine_fixture::run_prompt(
            &engine,
            "chat-1",
            &fixture.cwd(),
            "ordinary follow-up",
        ));
        runtime.block_on(crate::engine_fixture::next_frame(&mut events));
        pump(&runtime, cx);
        cx.read(|cx| {
            let snapshot = state
                .read(cx)
                .chat_usage
                .as_ref()
                .and_then(|usage| usage.context.clone())
                .expect("actual ordinary snapshot");
            assert!(!snapshot.preview);
            assert!(!has_workflow(&snapshot));
        });
    }
    /// The window root as the shell mounts it for selection: GPUI Kit's
    /// selection layer first, then the report.
    struct ReportHost {
        panel: Entity<ContextUsagePanel>,
    }

    impl Render for ReportHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .child(gpui::base::TextSelectionLayer)
                .child(self.panel.clone())
        }
    }

    fn report_entry(
        id: &str,
        kind: holt_proto::ChatContextEntryKind,
        content: &str,
    ) -> holt_proto::ChatContextEntry {
        holt_proto::ChatContextEntry {
            id: id.into(),
            kind,
            name: None,
            content: content.into(),
            estimated_tokens: 1,
            children: Vec::new(),
            tool_loading_state: None,
        }
    }

    #[gpui::test]
    fn report_text_joins_the_window_selection_in_reading_order(cx: &mut TestAppContext) {
        use holt_proto::ChatContextEntryKind as Kind;
        let _locale = crate::i18n::tests::locale_lock();
        cx.update(|cx| cx.set_global(Theme::default()));
        let state = cx.new(|_| AppState::new());
        state.update(cx, |state, cx| {
            state.chat_usage = Some(ChatUsage {
                context: Some(Arc::new(holt_proto::ChatContextSnapshot {
                    model: "gpt-test".into(),
                    cwd: None,
                    preview: false,
                    loading_mcp_servers: Vec::new(),
                    entries: vec![
                        report_entry(
                            "system",
                            Kind::SystemPrompt,
                            "system line one\nsystem line two",
                        ),
                        holt_proto::ChatContextEntry {
                            children: vec![report_entry("tool-0", Kind::Tool, "tool schema")],
                            ..report_entry("tools", Kind::ToolDefinitions, "")
                        },
                    ],
                })),
                ..Default::default()
            });
            cx.notify();
        });
        let window = cx.add_window({
            let state = state.clone();
            move |_, cx| ReportHost {
                panel: cx.new(|cx| ContextUsagePanel::new(state, cx)),
            }
        });
        let mut visual = gpui::VisualTestContext::from_window(*window, cx);
        visual.simulate_resize(gpui::size(px(1920.0), px(1600.0)));

        let system_row = visual.debug_bounds("context-entry-system").unwrap();
        visual.simulate_click(system_row.center(), Default::default());
        let system = visual.debug_bounds("context-content-system").unwrap();

        let tools_row = visual.debug_bounds("context-entry-tools").unwrap();
        visual.simulate_click(tools_row.center(), Default::default());
        let tool_row = visual.debug_bounds("context-entry-tool-0").unwrap();
        visual.simulate_click(tool_row.center(), Default::default());
        let tool = visual.debug_bounds("context-content-tool-0").unwrap();

        // From the start of the system prompt's first line to the end of the
        // tool schema's: every run between joins in reading order. A content box
        // pads its text 11px in and 9px down; the first line's middle sits
        // ~18px below the top.
        let start = point(system.left() + px(12.0), system.top() + px(18.0));
        let end = point(tool.right() - px(12.0), tool.top() + px(18.0));
        visual.simulate_mouse_down(start, gpui::MouseButton::Left, Default::default());
        visual.simulate_mouse_move(end, gpui::MouseButton::Left, Default::default());
        visual.simulate_mouse_up(end, gpui::MouseButton::Left, Default::default());
        let selected = |visual: &mut gpui::VisualTestContext| {
            // A run projects the selection onto its text as it paints.
            visual.update(|window, cx| {
                let _ = window.draw(cx);
                gpui::base::TextSelection::selected_text(window, cx)
            })
        };
        assert_eq!(
            selected(&mut visual),
            "system line one\nsystem line two\ntool schema"
        );

        // A press elsewhere in the window clears it.
        visual.simulate_click(point(px(4.0), px(4.0)), Default::default());
        assert_eq!(selected(&mut visual), "");
    }

    fn ctx_entry(
        id: &str,
        kind: holt_proto::ChatContextEntryKind,
        name: Option<&str>,
        tokens: u64,
        content: &str,
        children: Vec<holt_proto::ChatContextEntry>,
    ) -> holt_proto::ChatContextEntry {
        holt_proto::ChatContextEntry {
            id: id.into(),
            kind,
            name: name.map(str::to_string),
            content: content.into(),
            estimated_tokens: tokens,
            children,
            tool_loading_state: None,
        }
    }

    fn rich_snapshot() -> holt_proto::ChatContextSnapshot {
        use holt_proto::ChatContextEntryKind as Kind;
        use holt_proto::ToolLoadingState as Loading;
        let mut loaded_tool = ctx_entry(
            "mcp-0-tool-0",
            Kind::Tool,
            Some("mcp__figma__get"),
            400,
            "schema",
            Vec::new(),
        );
        loaded_tool.tool_loading_state = Some(Loading::Loaded);
        let mut deferred_tool = ctx_entry(
            "mcp-1-tool-0",
            Kind::Tool,
            Some("mcp__linear__list"),
            300,
            "catalog",
            Vec::new(),
        );
        deferred_tool.tool_loading_state = Some(Loading::Deferred);
        holt_proto::ChatContextSnapshot {
            model: "gpt-test".into(),
            cwd: Some("/workspace".into()),
            preview: false,
            loading_mcp_servers: Vec::new(),
            entries: vec![
                ctx_entry(
                    "system",
                    Kind::SystemPrompt,
                    None,
                    1000,
                    "system prompt body",
                    Vec::new(),
                ),
                ctx_entry(
                    "rule-0",
                    Kind::ProjectInstructions,
                    Some("/workspace/AGENTS.md"),
                    500,
                    "project rule body",
                    Vec::new(),
                ),
                ctx_entry(
                    "skills",
                    Kind::Skills,
                    None,
                    300,
                    "",
                    vec![ctx_entry(
                        "skill-0",
                        Kind::Skill,
                        Some("grill"),
                        300,
                        "skill body",
                        Vec::new(),
                    )],
                ),
                ctx_entry(
                    "tools",
                    Kind::ToolDefinitions,
                    None,
                    800,
                    "",
                    vec![
                        ctx_entry(
                            "tool-0",
                            Kind::Tool,
                            Some("read"),
                            500,
                            "read schema",
                            Vec::new(),
                        ),
                        ctx_entry(
                            "tool-1",
                            Kind::Tool,
                            Some("bash"),
                            300,
                            "bash schema",
                            Vec::new(),
                        ),
                    ],
                ),
                ctx_entry(
                    "mcp-0",
                    Kind::McpServer,
                    Some("figma"),
                    400,
                    "",
                    vec![loaded_tool],
                ),
                ctx_entry(
                    "mcp-1",
                    Kind::McpServer,
                    Some("linear"),
                    300,
                    "",
                    vec![deferred_tool],
                ),
                ctx_entry(
                    "message-bash",
                    Kind::ToolResult,
                    Some("bash"),
                    200,
                    "bash output",
                    Vec::new(),
                ),
                ctx_entry(
                    "message-read",
                    Kind::ToolResult,
                    Some("read"),
                    100,
                    "read output",
                    Vec::new(),
                ),
                ctx_entry(
                    "message-0",
                    Kind::UserMessage,
                    None,
                    150,
                    "user prompt",
                    Vec::new(),
                ),
                ctx_entry(
                    "message-1",
                    Kind::AssistantMessage,
                    None,
                    250,
                    "assistant reply",
                    Vec::new(),
                ),
            ],
        }
    }

    fn usage_for(snapshot: holt_proto::ChatContextSnapshot, occupancy: Occupancy) -> ChatUsage {
        ChatUsage {
            occupancy: holt_proto::ChatOccupancy {
                tokens: occupancy.tokens,
                context_window: occupancy.window,
                estimated: occupancy.estimated,
            },
            context: Some(Arc::new(snapshot)),
            ..Default::default()
        }
    }

    #[test]
    fn stone_label_layouts_stay_inside_cells_and_use_safe_text_chord() {
        let inputs = vec![
            voronoi::VoronoiInput {
                id: "shell".into(),
                visual_weight: 5000.0,
                is_free: false,
            },
            voronoi::VoronoiInput {
                id: "files".into(),
                visual_weight: 2800.0,
                is_free: false,
            },
            voronoi::VoronoiInput {
                id: "dialogue".into(),
                visual_weight: 2400.0,
                is_free: false,
            },
            voronoi::VoronoiInput {
                id: "tools".into(),
                visual_weight: 450.0,
                is_free: false,
            },
            voronoi::VoronoiInput {
                id: "mcp".into(),
                visual_weight: 420.0,
                is_free: false,
            },
            voronoi::VoronoiInput {
                id: "sys_rules".into(),
                visual_weight: 320.0,
                is_free: false,
            },
            voronoi::VoronoiInput {
                id: "free".into(),
                visual_weight: 2000.0,
                is_free: true,
            },
        ];
        for (w, h) in [
            (488.0, 226.0),
            (300.0, 226.0),
            (900.0, 260.0),
            (240.0, 160.0),
        ] {
            let cells = voronoi::compute_weighted_voronoi(&inputs, w, h);
            assert!(!cells.is_empty());
            let mut any_label = false;
            for cell in &cells {
                for glyph in [StoneGlyph::Solid, StoneGlyph::None] {
                    let Some(layout) = stone_label_layout(cell, glyph) else {
                        continue;
                    };
                    any_label = true;
                    assert!(layout.box_width > 0.0);
                    assert!(layout.box_width <= LABEL_MAX_WIDTH + 0.001);
                    assert!(layout.box_width <= cell.safe_text_chord + 0.001);
                    assert!(cell.inradius >= TOKENS_LABEL_MIN_INRADIUS);
                    match layout.tier {
                        LabelTier::Full => assert!(cell.inradius >= FULL_LABEL_MIN_INRADIUS),
                        LabelTier::Compact => assert!(cell.inradius >= COMPACT_LABEL_MIN_INRADIUS),
                        LabelTier::TokensOnly => {}
                    }
                    let height = match layout.tier {
                        LabelTier::Full => 32.0,
                        LabelTier::Compact => 28.0,
                        LabelTier::TokensOnly => 13.0,
                    };
                    let left = layout.center_x - layout.box_width / 2.0;
                    let right = layout.center_x + layout.box_width / 2.0;
                    let top = layout.top;
                    let bottom = layout.top + height;
                    for corner in [(left, top), (right, top), (left, bottom), (right, bottom)] {
                        assert!(
                            voronoi::point_in_polygon(corner, &cell.polygon),
                            "{} label {:?} corner {corner:?} escapes at {w}x{h}",
                            cell.id,
                            layout.tier,
                        );
                    }
                    if let Some((gx, gy)) = layout.glyph_center {
                        assert!(cell.inradius >= GLYPH_MIN_INRADIUS);
                        assert!(voronoi::point_in_polygon((gx, gy), &cell.polygon));
                        assert!(glyph != StoneGlyph::None);
                    }
                }
            }
            assert!(any_label, "expected at least one label at {w}x{h}");
        }
        let tiny = voronoi::VoronoiCell {
            id: "tiny".into(),
            is_free: false,
            polygon: vec![(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0)],
            ripples: Vec::new(),
            centroid: (5.0, 5.0),
            visual_center: (5.0, 5.0),
            inradius: 2.0,
            safe_text_chord: 0.0,
        };
        assert!(stone_label_layout(&tiny, StoneGlyph::Solid).is_none());
    }

    #[test]
    fn tooltip_placement_clamps_inside_panel_and_respects_narrow_width() {
        for width in [300.0, 520.0, 900.0] {
            let placement = tooltip_placement((width / 2.0, 100.0), width, 226.0).unwrap();
            assert_eq!(placement.width, TOOLTIP_MAX_WIDTH);
            assert!(placement.left >= 8.0 - 0.001);
            assert!(placement.left + placement.width <= width - 8.0 + 0.001);
            assert!(placement.right >= 8.0 - 0.001);
        }
        let right_edge = tooltip_placement((460.0, 170.0), 520.0, 226.0).unwrap();
        assert!(right_edge.align_right);
        assert!(right_edge.right > 0.0);
        assert!(right_edge.top + TOOLTIP_HEIGHT <= 170.0);
        let tight = tooltip_placement((150.0, 113.0), 200.0, 226.0).unwrap();
        assert_eq!(tight.width, 184.0);
        assert!(!tight.align_right);
        assert!(tight.left >= 8.0 - 0.001);
        assert!(tight.left + tight.width <= 200.0 - 8.0 + 0.001);
        for anchor in [
            (0.0, 0.0),
            (520.0, 0.0),
            (0.0, 226.0),
            (520.0, 226.0),
            (260.0, 113.0),
        ] {
            let placement = tooltip_placement(anchor, 520.0, 226.0).unwrap();
            assert!(placement.left >= 8.0 - 0.001);
            assert!(placement.left + placement.width <= 520.0 - 8.0 + 0.001);
            assert!(placement.top >= 8.0 - 0.001);
            assert!(placement.top + TOOLTIP_HEIGHT <= 226.0 - 8.0 + 0.001);
        }
        assert!(tooltip_placement((45.0, 40.0), 90.0, 80.0).is_none());
        let short = tooltip_placement((100.0, 50.0), 300.0, 50.0).unwrap();
        assert_eq!(short.top, 0.0);
    }

    #[test]
    fn tooltip_share_text_guards_zero_usage_and_unknown_window() {
        let _locale = crate::i18n::tests::locale_lock();
        assert_eq!(share_percent_label(0, 0), "0%");
        let free = GardenStone {
            id: "free".into(),
            title: "Free".into(),
            short: "Free".into(),
            tokens: 250,
            fill: gpui::transparent_black(),
            rim: gpui::transparent_black(),
            dot: gpui::transparent_black(),
            glyph: StoneGlyph::None,
            hint: String::new(),
            is_free: true,
            visual_weight: 1.0,
        };
        assert_eq!(stone_share_text(&free, 0, Some(1000)), "25% free");
        assert_eq!(stone_share_text(&free, 0, None), "— free");
        assert_eq!(stone_share_text(&free, 0, Some(0)), "— free");
        let used = GardenStone {
            id: "shell".into(),
            is_free: false,
            tokens: 0,
            ..free
        };
        let text = stone_share_text(&used, 0, None);
        assert!(text.contains("0%"), "{text}");
        assert!(!text.contains("NaN"), "{text}");
    }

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

    #[test]
    fn scroll_indices_match_narrow_and_wide_tree_shapes() {
        let _locale = crate::i18n::tests::locale_lock();
        let palette = KansoPalette::from_theme(&Theme::dark());
        let report = ContextUsagePanel::build_report(
            &rich_snapshot(),
            &Occupancy {
                tokens: 5000,
                window: Some(1_000_000),
                estimated: false,
            },
            &palette,
        );
        assert_eq!(report.scroll_index_for("conversation", true), Some(0));
        assert_eq!(report.scroll_index_for("conversation", false), Some(2));
        let session_rows = report.groups[0].rows.len();
        let setup_first_row_wide = 1 + session_rows + 1;
        assert_eq!(
            report.scroll_index_for("system", true),
            Some(setup_first_row_wide)
        );
        let mut expected = 0usize;
        for group in &report.groups {
            let header_index = expected;
            expected += 1;
            for row in &group.rows {
                let wide = report.scroll_index_for(&row.id, true).expect("row index");
                assert_eq!(wide, expected, "wide index for {}", row.id);
                assert_eq!(
                    report.scroll_index_for(&row.id, false),
                    Some(wide + 2),
                    "narrow index for {}",
                    row.id
                );
                expected += 1;
            }
            if group.id == "session" {
                assert_eq!(
                    report.scroll_index_for("conversation", true),
                    Some(header_index)
                );
            }
        }
        assert_eq!(report.scroll_index_for("no-such-row", true), None);
        assert_eq!(report.scroll_index_for("no-such-row", false), None);
    }

    #[test]
    fn boundary_reports_handle_empty_unknown_window_extremes_and_single_stones() {
        let _locale = crate::i18n::tests::locale_lock();
        let palette = KansoPalette::from_theme(&Theme::dark());
        let empty = holt_proto::ChatContextSnapshot::default();
        for occupancy in [
            Occupancy {
                tokens: 0,
                window: None,
                estimated: false,
            },
            Occupancy {
                tokens: 0,
                window: Some(0),
                estimated: false,
            },
            Occupancy {
                tokens: 0,
                window: Some(1000),
                estimated: true,
            },
        ] {
            let report = ContextUsagePanel::build_report(&empty, &occupancy, &palette);
            assert_eq!(report.entries_total, 0);
            assert!(report.groups.is_empty());
            assert!(report.stones.is_empty());
            assert_eq!(report.model_label, "—");
        }
        let rich = rich_snapshot();
        let unknown = ContextUsagePanel::build_report(
            &rich,
            &Occupancy {
                tokens: 5000,
                window: None,
                estimated: false,
            },
            &palette,
        );
        assert!(unknown.free_tokens.is_none());
        assert!(unknown.stone_by_id("free").is_none());
        assert!(!unknown.stones.is_empty());
        let zero_window = ContextUsagePanel::build_report(
            &rich,
            &Occupancy {
                tokens: 5000,
                window: Some(0),
                estimated: false,
            },
            &palette,
        );
        assert!(zero_window.free_tokens.is_none());
        assert!(zero_window.stone_by_id("free").is_none());
        for (tokens, window) in [
            (1u64, 1_000_000u64),
            (999_999u64, 1_000_000u64),
            (u64::MAX - 1, u64::MAX),
            (0u64, u64::MAX),
        ] {
            let occupancy = Occupancy {
                tokens,
                window: Some(window),
                estimated: false,
            };
            let report = ContextUsagePanel::build_report(&rich, &occupancy, &palette);
            assert!(!report.stones.is_empty());
            assert!(
                report
                    .stones
                    .iter()
                    .all(|stone| stone.visual_weight.is_finite())
            );
            let pct = percent(tokens as f64 / window as f64);
            assert!(pct.ends_with('%') && !pct.contains("NaN"), "{pct}");
            let inputs: Vec<voronoi::VoronoiInput> = report
                .stones
                .iter()
                .map(|stone| voronoi::VoronoiInput {
                    id: stone.id.clone(),
                    visual_weight: stone.visual_weight,
                    is_free: stone.is_free,
                })
                .collect();
            let cells = voronoi::compute_weighted_voronoi(&inputs, 472.0, 210.0);
            assert!(cells.iter().all(|cell| cell.inradius.is_finite()));
        }
        let single = holt_proto::ChatContextSnapshot {
            model: "only".into(),
            entries: vec![ctx_entry(
                "system",
                holt_proto::ChatContextEntryKind::SystemPrompt,
                None,
                500,
                "system",
                Vec::new(),
            )],
            ..Default::default()
        };
        let single_report = ContextUsagePanel::build_report(
            &single,
            &Occupancy {
                tokens: 500,
                window: Some(1000),
                estimated: false,
            },
            &palette,
        );
        let ids: Vec<&str> = single_report.stones.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["sys_rules", "free"]);
        let cells = voronoi::compute_weighted_voronoi(
            &single_report
                .stones
                .iter()
                .map(|stone| voronoi::VoronoiInput {
                    id: stone.id.clone(),
                    visual_weight: stone.visual_weight,
                    is_free: stone.is_free,
                })
                .collect::<Vec<_>>(),
            472.0,
            210.0,
        );
        assert_eq!(cells.len(), 2);
        let many = holt_proto::ChatContextSnapshot {
            model: "many".into(),
            entries: vec![
                ctx_entry(
                    "system",
                    holt_proto::ChatContextEntryKind::SystemPrompt,
                    None,
                    1,
                    "s",
                    Vec::new(),
                ),
                ctx_entry(
                    "tools",
                    holt_proto::ChatContextEntryKind::ToolDefinitions,
                    None,
                    1,
                    "",
                    Vec::new(),
                ),
                ctx_entry(
                    "rule-0",
                    holt_proto::ChatContextEntryKind::ProjectInstructions,
                    Some("/w/AGENTS.md"),
                    1,
                    "r",
                    Vec::new(),
                ),
                ctx_entry(
                    "skills",
                    holt_proto::ChatContextEntryKind::Skills,
                    None,
                    1,
                    "",
                    Vec::new(),
                ),
                ctx_entry(
                    "mcp-0",
                    holt_proto::ChatContextEntryKind::McpServer,
                    Some("srv"),
                    1,
                    "",
                    Vec::new(),
                ),
                ctx_entry(
                    "message-bash",
                    holt_proto::ChatContextEntryKind::ToolResult,
                    Some("bash"),
                    1,
                    "b",
                    Vec::new(),
                ),
                ctx_entry(
                    "message-read",
                    holt_proto::ChatContextEntryKind::ToolResult,
                    Some("read"),
                    1,
                    "r",
                    Vec::new(),
                ),
                ctx_entry(
                    "message-0",
                    holt_proto::ChatContextEntryKind::UserMessage,
                    None,
                    1,
                    "u",
                    Vec::new(),
                ),
            ],
            ..Default::default()
        };
        let many_report = ContextUsagePanel::build_report(
            &many,
            &Occupancy {
                tokens: 8,
                window: Some(1_000_000),
                estimated: false,
            },
            &palette,
        );
        assert_eq!(many_report.stones.len(), 7);
        let cells = voronoi::compute_weighted_voronoi(
            &many_report
                .stones
                .iter()
                .map(|stone| voronoi::VoronoiInput {
                    id: stone.id.clone(),
                    visual_weight: stone.visual_weight,
                    is_free: stone.is_free,
                })
                .collect::<Vec<_>>(),
            300.0,
            180.0,
        );
        assert_eq!(cells.len(), many_report.stones.len());
        assert!(cells.iter().all(|cell| cell.polygon.len() >= 3));
    }

    #[test]
    fn usage_copy_has_localized_fallbacks_and_consistent_terminology() {
        let _locale = crate::i18n::tests::locale_lock();
        assert_eq!(
            t!("conversation_transcript.usage.report.project_instructions"),
            "Project instructions"
        );
        assert_eq!(
            t!(
                "conversation_transcript.usage.report.project_instructions",
                locale = "zh-CN"
            ),
            "项目指令"
        );
        assert_eq!(
            t!(
                "conversation_transcript.usage.report.mcp_server",
                server = "figma"
            ),
            "MCP · figma"
        );
        assert_eq!(
            t!(
                "conversation_transcript.usage.report.mcp_server",
                server = "figma",
                locale = "zh-CN"
            ),
            "MCP · figma"
        );
        assert_eq!(
            t!(
                "conversation_transcript.usage.category.system_prompt",
                locale = "zh-CN"
            ),
            "系统提示词"
        );
        assert_eq!(
            t!(
                "conversation_transcript.usage.report.system_prompt",
                locale = "zh-CN"
            ),
            "系统提示词"
        );
        assert_eq!(
            t!(
                "conversation_transcript.usage.report.free_stone",
                locale = "zh-CN"
            ),
            "余量"
        );
        assert_eq!(
            t!(
                "conversation_transcript.usage.report.stone_free_pct",
                percent = "5%",
                locale = "zh-CN"
            ),
            "余量 5%"
        );
        rust_i18n::set_locale("zh-CN");
        let instructions = ctx_entry(
            "project-instructions",
            holt_proto::ChatContextEntryKind::ProjectInstructions,
            None,
            1,
            "",
            Vec::new(),
        );
        assert_eq!(ContextUsagePanel::entry_title(&instructions), "项目指令");
        let mcp = ctx_entry(
            "mcp",
            holt_proto::ChatContextEntryKind::McpServer,
            Some("figma"),
            1,
            "",
            Vec::new(),
        );
        assert_eq!(ContextUsagePanel::entry_title(&mcp), "MCP · figma");
        let mcp_unnamed = ctx_entry(
            "mcp",
            holt_proto::ChatContextEntryKind::McpServer,
            None,
            1,
            "",
            Vec::new(),
        );
        assert_eq!(ContextUsagePanel::entry_title(&mcp_unnamed), "MCP");
        crate::i18n::tests::reset_locale();
    }

    #[test]
    fn stone_for_section_maps_multi_row_stones() {
        assert_eq!(stone_for_section("system", "unknown"), "sys_rules");
        assert_eq!(stone_for_section("rules", "rules"), "sys_rules");
        assert_eq!(stone_for_section("skills", "skills"), "sys_rules");
        assert_eq!(stone_for_section("mcp-0", "mcp-0"), "mcp");
        assert_eq!(stone_for_section("mcp-3", "mcp-3"), "mcp");
        assert_eq!(stone_for_section("tools", "tools"), "tools");
        assert_eq!(stone_for_section("shell", "shell"), "shell");
    }

    struct MountedReport {
        state: Entity<AppState>,
        window: gpui::WindowHandle<ReportHost>,
        visual: gpui::VisualTestContext,
    }

    fn mount_report(
        cx: &mut TestAppContext,
        usage: Option<ChatUsage>,
        width: f32,
        height: f32,
    ) -> MountedReport {
        cx.update(|cx| cx.set_global(Theme::default()));
        let state = cx.new(|_| AppState::new());
        if let Some(usage) = usage {
            state.update(cx, |state, cx| {
                state.chat_usage = Some(usage);
                cx.notify();
            });
        }
        let window = cx.add_window({
            let state = state.clone();
            move |_, cx| ReportHost {
                panel: cx.new(|cx| ContextUsagePanel::new(state, cx)),
            }
        });
        let visual = gpui::VisualTestContext::from_window(*window, cx);
        visual.simulate_resize(gpui::size(px(width), px(height)));
        MountedReport {
            state,
            window,
            visual,
        }
    }

    fn garden_cell_point(
        cx: &TestAppContext,
        window: &gpui::WindowHandle<ReportHost>,
        cell_id: &str,
    ) -> gpui::Point<gpui::Pixels> {
        cx.read(|cx| {
            let host = window.read(cx).expect("report host");
            let panel = host.panel.read(cx);
            let bounds = panel.garden_bounds.get();
            let cache = panel.voronoi_cache.borrow();
            let cell = cache
                .as_ref()
                .expect("voronoi cells")
                .cells
                .iter()
                .find(|cell| cell.id == cell_id)
                .unwrap_or_else(|| panic!("cell {cell_id} missing"));
            point(
                bounds.origin.x + px(cell.visual_center.0),
                bounds.origin.y + px(cell.visual_center.1),
            )
        })
    }

    type PanelSnapshot = (
        Option<String>,
        Option<String>,
        Option<(f32, f32)>,
        HashSet<String>,
        Option<String>,
        Option<String>,
    );

    fn panel_snapshot(
        cx: &TestAppContext,
        window: &gpui::WindowHandle<ReportHost>,
    ) -> PanelSnapshot {
        cx.read(|cx| {
            let panel = window.read(cx).expect("report host").panel.read(cx);
            (
                panel.selected_stone.clone(),
                panel.hovered_stone.clone(),
                panel.hover_local,
                panel.expanded.clone(),
                panel.pending_reveal.clone(),
                panel.pending_scroll.clone(),
            )
        })
    }

    #[gpui::test]
    fn garden_hover_shows_clamped_tooltip_and_reuses_cached_report(cx: &mut TestAppContext) {
        let _locale = crate::i18n::tests::locale_lock();
        let mounted = mount_report(
            cx,
            Some(usage_for(
                rich_snapshot(),
                Occupancy {
                    tokens: 5000,
                    window: Some(1_000_000),
                    estimated: false,
                },
            )),
            520.0,
            900.0,
        );
        let window = mounted.window;
        let mut visual = mounted.visual;
        cx.run_until_parked();
        let garden = visual.debug_bounds("context-usage-garden").unwrap();
        assert!(visual.debug_bounds("context-usage-tooltip").is_none());
        let report_before = cx.read(|cx| {
            window
                .read(cx)
                .unwrap()
                .panel
                .read(cx)
                .report_cache
                .as_ref()
                .unwrap()
                .report
                .clone()
        });

        let shell_point = garden_cell_point(cx, &window, "shell");
        visual.simulate_mouse_move(shell_point, None, Default::default());
        visual.run_until_parked();
        let (_, hovered, hover_local, _, _, _) = panel_snapshot(cx, &window);
        assert_eq!(hovered.as_deref(), Some("shell"));
        assert!(hover_local.is_some());
        let tooltip = visual
            .debug_bounds("context-usage-tooltip")
            .expect("tooltip");
        assert!(
            tooltip.size.width <= px(TOOLTIP_MAX_WIDTH + 0.5),
            "tooltip width {} exceeded compact cap",
            f32::from(tooltip.size.width)
        );
        assert!(tooltip.left() >= garden.left() - px(0.5));
        assert!(tooltip.right() <= garden.right() + px(0.5));
        assert!(tooltip.top() >= garden.top() - px(0.5));
        assert!(tooltip.bottom() <= garden.bottom() + px(0.5));
        let report_after = cx.read(|cx| {
            window
                .read(cx)
                .unwrap()
                .panel
                .read(cx)
                .report_cache
                .as_ref()
                .unwrap()
                .report
                .clone()
        });
        assert!(
            Arc::ptr_eq(&report_before, &report_after),
            "hover repaints must reuse the cached report model"
        );

        let free_point = garden_cell_point(cx, &window, "free");
        visual.simulate_mouse_move(free_point, None, Default::default());
        visual.run_until_parked();
        let free_tip = visual
            .debug_bounds("context-usage-tooltip")
            .expect("free tooltip");
        assert!(free_tip.size.width <= px(TOOLTIP_MAX_WIDTH + 0.5));
        assert!(free_tip.left() >= garden.left() - px(0.5));
        assert!(free_tip.right() <= garden.right() + px(0.5));
        assert!(free_tip.top() >= garden.top() - px(0.5));
        assert!(free_tip.bottom() <= garden.bottom() + px(0.5));

        let row = visual.debug_bounds("context-entry-system").unwrap();
        visual.simulate_mouse_move(row.center(), None, Default::default());
        visual.run_until_parked();
        let (_, hovered, hover_local, _, _, _) = panel_snapshot(cx, &window);
        let hovered_row = cx.read(|cx| window.read(cx).unwrap().panel.read(cx).hovered_row.clone());
        assert_eq!(hovered.as_deref(), Some("sys_rules"));
        assert_eq!(hovered_row.as_deref(), Some("system"));
        assert!(row_is_hovered(
            hovered_row.as_deref(),
            hovered.as_deref(),
            "system",
            "sys_rules"
        ));
        assert!(!row_is_hovered(
            hovered_row.as_deref(),
            hovered.as_deref(),
            "rules",
            "sys_rules"
        ));
        assert!(!row_is_hovered(
            hovered_row.as_deref(),
            hovered.as_deref(),
            "skills",
            "sys_rules"
        ));
        assert!(
            hover_local.is_none(),
            "row hover does not show floating tooltip"
        );
        assert!(
            visual.debug_bounds("context-usage-tooltip").is_none(),
            "hovering a list row spotlights its stone without popping a tooltip"
        );

        // Moving back over a stone clears `hovered_row` so constituent rows
        // highlight together when hovering the stone itself.
        let sys_point = garden_cell_point(cx, &window, "sys_rules");
        visual.simulate_mouse_move(sys_point, None, Default::default());
        visual.run_until_parked();
        let (_, hovered, hover_local, _, _, _) = panel_snapshot(cx, &window);
        let hovered_row = cx.read(|cx| window.read(cx).unwrap().panel.read(cx).hovered_row.clone());
        assert_eq!(hovered.as_deref(), Some("sys_rules"));
        assert!(hovered_row.is_none());
        assert!(hover_local.is_some());
        assert!(row_is_hovered(
            hovered_row.as_deref(),
            hovered.as_deref(),
            "rules",
            "sys_rules"
        ));

        visual.simulate_mouse_move(point(px(2.0), px(2.0)), None, Default::default());
        visual.run_until_parked();
        let (_, hovered, hover_local, _, _, _) = panel_snapshot(cx, &window);
        let hovered_row = cx.read(|cx| window.read(cx).unwrap().panel.read(cx).hovered_row.clone());
        assert!(hovered.is_none());
        assert!(hovered_row.is_none());
        assert!(hover_local.is_none());
        assert!(visual.debug_bounds("context-usage-tooltip").is_none());
    }

    #[gpui::test]
    fn narrow_and_wide_render_their_selected_tree_and_reveal_scrolls(cx: &mut TestAppContext) {
        let _locale = crate::i18n::tests::locale_lock();
        let mounted = mount_report(
            cx,
            Some(usage_for(
                rich_snapshot(),
                Occupancy {
                    tokens: 5000,
                    window: Some(1_000_000),
                    estimated: false,
                },
            )),
            900.0,
            320.0,
        );
        let window = mounted.window;
        let mut visual = mounted.visual;
        cx.run_until_parked();
        let summary = visual.debug_bounds("context-usage-summary").unwrap();
        let scroll = visual.debug_bounds("context-usage-scroll").unwrap();
        assert!(
            summary.right() <= scroll.left() + px(1.0),
            "wide summary lives in the left column"
        );
        assert!(scroll.left() > px(0.0));
        window
            .update(cx, |host, _, cx| {
                host.panel
                    .update(cx, |panel, cx| panel.reveal_section("rules", cx))
            })
            .unwrap();
        visual.run_until_parked();
        let (selected, expanded, pending, offset_y) = cx.read(|cx| {
            let panel = window.read(cx).unwrap().panel.read(cx);
            (
                panel.selected_stone.clone(),
                panel.expanded.clone(),
                panel.pending_reveal.clone(),
                f32::from(panel.scroll.offset().y),
            )
        });
        assert_eq!(selected.as_deref(), Some("sys_rules"));
        assert!(expanded.contains("rules"));
        assert!(pending.is_none());
        assert!(
            offset_y < 0.0,
            "wide reveal scrolled the right list: {offset_y}"
        );

        visual.simulate_resize(gpui::size(px(520.0), px(320.0)));
        visual.run_until_parked();
        let summary = visual.debug_bounds("context-usage-summary").unwrap();
        let scroll = visual.debug_bounds("context-usage-scroll").unwrap();
        assert!(summary.left() >= scroll.left() - px(0.5));
        assert!(summary.right() <= scroll.right() + px(0.5));
        assert_eq!(scroll.size.width, px(520.0));
        window
            .update(cx, |host, _, cx| {
                host.panel
                    .update(cx, |panel, cx| panel.reveal_section("system", cx))
            })
            .unwrap();
        visual.run_until_parked();
        let (selected, expanded, pending, offset_y) = cx.read(|cx| {
            let panel = window.read(cx).unwrap().panel.read(cx);
            (
                panel.selected_stone.clone(),
                panel.expanded.clone(),
                panel.pending_reveal.clone(),
                f32::from(panel.scroll.offset().y),
            )
        });
        assert_eq!(selected.as_deref(), Some("sys_rules"));
        assert!(expanded.contains("system"));
        assert!(pending.is_none());
        assert!(
            offset_y < 0.0,
            "narrow reveal scrolled the list: {offset_y}"
        );
    }

    #[gpui::test]
    fn stone_and_row_selection_stay_in_sync_for_multi_row_stones(cx: &mut TestAppContext) {
        let _locale = crate::i18n::tests::locale_lock();
        let mounted = mount_report(
            cx,
            Some(usage_for(
                rich_snapshot(),
                Occupancy {
                    tokens: 5000,
                    window: Some(1_000_000),
                    estimated: false,
                },
            )),
            900.0,
            1200.0,
        );
        let window = mounted.window;
        let mut visual = mounted.visual;
        cx.run_until_parked();

        let sys_rules_point = garden_cell_point(cx, &window, "sys_rules");
        visual.simulate_click(sys_rules_point, Default::default());
        visual.run_until_parked();
        let (selected, _, _, expanded, _, _) = panel_snapshot(cx, &window);
        assert_eq!(selected.as_deref(), Some("sys_rules"));
        assert!(expanded.contains("system"));
        assert!(expanded.contains("rules"));
        assert!(expanded.contains("skills"));
        assert!(visual.debug_bounds("context-content-system").is_some());
        assert!(visual.debug_bounds("context-entry-rule-project").is_some());
        assert!(visual.debug_bounds("context-entry-skill-0").is_some());

        visual.simulate_click(sys_rules_point, Default::default());
        visual.run_until_parked();
        let (selected, _, _, expanded, _, _) = panel_snapshot(cx, &window);
        assert!(selected.is_none());
        assert!(!expanded.contains("system"));
        assert!(!expanded.contains("rules"));
        assert!(!expanded.contains("skills"));
        assert!(visual.debug_bounds("context-content-system").is_none());

        let mcp_point = garden_cell_point(cx, &window, "mcp");
        visual.simulate_click(mcp_point, Default::default());
        visual.run_until_parked();
        let (selected, _, _, expanded, _, _) = panel_snapshot(cx, &window);
        assert_eq!(selected.as_deref(), Some("mcp"));
        assert!(expanded.contains("mcp-0"));
        assert!(expanded.contains("mcp-1"));
        assert!(visual.debug_bounds("context-entry-mcp-0-tool-0").is_some());
        assert!(visual.debug_bounds("context-entry-mcp-1-tool-0").is_some());

        let free_point = garden_cell_point(cx, &window, "free");
        visual.simulate_click(free_point, Default::default());
        visual.run_until_parked();
        let (selected, _, _, _, _, _) = panel_snapshot(cx, &window);
        assert!(selected.is_none(), "free stone clears selection");

        let mcp_row = visual.debug_bounds("context-entry-mcp-1").unwrap();
        visual.simulate_click(mcp_row.center(), Default::default());
        visual.run_until_parked();
        let (selected, _, _, expanded, _, _) = panel_snapshot(cx, &window);
        assert_eq!(selected.as_deref(), Some("mcp"));
        assert!(
            !expanded.contains("mcp-1"),
            "the stone click left the row open, so a row click toggles it closed"
        );
        visual.simulate_click(mcp_row.center(), Default::default());
        visual.run_until_parked();
        let (selected, _, _, expanded, _, _) = panel_snapshot(cx, &window);
        assert_eq!(selected.as_deref(), Some("mcp"));
        assert!(expanded.contains("mcp-1"));

        let mcp_row_zero = visual.debug_bounds("context-entry-mcp-0").unwrap();
        visual.simulate_mouse_move(mcp_row_zero.center(), None, Default::default());
        visual.run_until_parked();
        let (selected, hovered, hover_local, _, _, _) = panel_snapshot(cx, &window);
        assert_eq!(selected.as_deref(), Some("mcp"));
        assert_eq!(hovered.as_deref(), Some("mcp"));
        assert!(hover_local.is_none());
        visual.simulate_click(mcp_row_zero.center(), Default::default());
        visual.run_until_parked();
        let (selected, _, _, expanded, _, _) = panel_snapshot(cx, &window);
        assert_eq!(selected.as_deref(), Some("mcp"));
        assert!(!expanded.contains("mcp-0"));
        assert!(expanded.contains("mcp-1"));
        let mcp_row_one = visual.debug_bounds("context-entry-mcp-1").unwrap();
        visual.simulate_click(mcp_row_one.center(), Default::default());
        visual.run_until_parked();
        let (selected, _, _, expanded, _, _) = panel_snapshot(cx, &window);
        assert!(
            selected.is_none(),
            "collapsing the last expanded row clears selected_stone"
        );
        assert!(!expanded.contains("mcp-1"));
        visual.simulate_mouse_move(point(px(2.0), px(2.0)), None, Default::default());
        visual.run_until_parked();
        let (_, hovered, hover_local, _, _, _) = panel_snapshot(cx, &window);
        assert!(hovered.is_none());
        assert!(hover_local.is_none());
    }

    #[gpui::test]
    fn reveal_waits_for_real_targets_and_never_selects_missing_stones(cx: &mut TestAppContext) {
        use holt_proto::ChatContextEntryKind as Kind;
        let _locale = crate::i18n::tests::locale_lock();
        let dialogue_only = holt_proto::ChatContextSnapshot {
            model: "gpt-test".into(),
            entries: vec![ctx_entry(
                "message-0",
                Kind::UserMessage,
                None,
                100,
                "hi",
                Vec::new(),
            )],
            ..Default::default()
        };
        let mounted = mount_report(
            cx,
            Some(usage_for(
                dialogue_only,
                Occupancy {
                    tokens: 100,
                    window: Some(1000),
                    estimated: false,
                },
            )),
            520.0,
            700.0,
        );
        let state = mounted.state;
        let window = mounted.window;
        let mut visual = mounted.visual;
        cx.run_until_parked();

        window
            .update(cx, |host, _, cx| {
                host.panel
                    .update(cx, |panel, cx| panel.reveal_section("conversation", cx))
            })
            .unwrap();
        visual.run_until_parked();
        let (selected, _, _, expanded, pending, _) = panel_snapshot(cx, &window);
        assert_eq!(selected.as_deref(), Some("dialogue"));
        assert!(expanded.contains("dialogue"));
        assert!(pending.is_none());

        window
            .update(cx, |host, _, cx| {
                host.panel
                    .update(cx, |panel, cx| panel.reveal_section("mcp-0", cx))
            })
            .unwrap();
        visual.run_until_parked();
        let (selected, _, _, expanded, pending, _) = panel_snapshot(cx, &window);
        assert_ne!(selected.as_deref(), Some("mcp"));
        assert!(expanded.contains("mcp-0"));
        assert_eq!(pending.as_deref(), Some("mcp-0"));

        let with_mcp = holt_proto::ChatContextSnapshot {
            model: "gpt-test".into(),
            loading_mcp_servers: vec!["figma".into(), "linear".into()],
            entries: vec![
                ctx_entry("message-0", Kind::UserMessage, None, 100, "hi", Vec::new()),
                ctx_entry("mcp-0", Kind::McpServer, Some("figma"), 400, "", Vec::new()),
            ],
            ..Default::default()
        };
        state.update(cx, |state, cx| {
            state.chat_usage = Some(usage_for(
                with_mcp,
                Occupancy {
                    tokens: 500,
                    window: Some(1000),
                    estimated: false,
                },
            ));
            cx.notify();
        });
        visual.run_until_parked();
        let (selected, _, _, expanded, pending, _) = panel_snapshot(cx, &window);
        assert_eq!(selected.as_deref(), Some("mcp"));
        assert!(expanded.contains("mcp-0"));
        assert!(pending.is_none());
        assert!(visual.debug_bounds("context-usage-mcp-loading").is_some());

        // No session rows at all: the conversation reveal stays queued and
        // never selects a nonexistent shell stone.
        let setup_only = holt_proto::ChatContextSnapshot {
            model: "gpt-test".into(),
            entries: vec![ctx_entry(
                "system",
                Kind::SystemPrompt,
                None,
                300,
                "system",
                Vec::new(),
            )],
            ..Default::default()
        };
        let mounted = mount_report(
            cx,
            Some(usage_for(
                setup_only,
                Occupancy {
                    tokens: 300,
                    window: Some(1000),
                    estimated: false,
                },
            )),
            520.0,
            700.0,
        );
        let window2 = mounted.window;
        let visual2 = mounted.visual;
        cx.run_until_parked();
        window2
            .update(cx, |host, _, cx| {
                host.panel
                    .update(cx, |panel, cx| panel.reveal_section("conversation", cx))
            })
            .unwrap();
        visual2.run_until_parked();
        let (selected, _, _, _, pending, _) = panel_snapshot(cx, &window2);
        assert!(selected.is_none());
        assert_eq!(pending.as_deref(), Some("conversation"));
        let _ = visual;
    }

    #[gpui::test]
    fn snapshot_changes_prune_stale_state_and_chat_switches_reset_it(cx: &mut TestAppContext) {
        use holt_proto::ChatContextEntryKind as Kind;
        let _locale = crate::i18n::tests::locale_lock();
        let mounted = mount_report(
            cx,
            Some(usage_for(
                rich_snapshot(),
                Occupancy {
                    tokens: 5000,
                    window: Some(1_000_000),
                    estimated: false,
                },
            )),
            520.0,
            700.0,
        );
        let state = mounted.state;
        let window = mounted.window;
        let mut visual = mounted.visual;
        cx.run_until_parked();
        let tools_point = garden_cell_point(cx, &window, "tools");
        visual.simulate_click(tools_point, Default::default());
        visual.run_until_parked();
        let (selected, _, _, expanded, _, _) = panel_snapshot(cx, &window);
        assert_eq!(selected.as_deref(), Some("tools"));
        assert!(expanded.contains("tools"));
        window
            .update(cx, |host, _, cx| {
                host.panel.update(cx, |panel, _| {
                    panel.hovered_stone = Some("tools".into());
                    panel.hover_local = Some((10.0, 10.0));
                    panel.expanded.insert("orphan".into());
                    panel.pending_scroll = Some("tools".into());
                    panel.scroll.set_offset(point(px(0.0), px(-40.0)));
                });
            })
            .unwrap();
        let stripped = holt_proto::ChatContextSnapshot {
            model: "gpt-test".into(),
            entries: vec![ctx_entry(
                "message-0",
                Kind::UserMessage,
                None,
                100,
                "hi",
                Vec::new(),
            )],
            ..Default::default()
        };
        state.update(cx, |state, cx| {
            state.chat_usage = Some(usage_for(
                stripped,
                Occupancy {
                    tokens: 100,
                    window: Some(1000),
                    estimated: false,
                },
            ));
            cx.notify();
        });
        visual.run_until_parked();
        let (selected, hovered, hover_local, expanded, _, pending_scroll) =
            panel_snapshot(cx, &window);
        assert!(selected.is_none());
        assert!(hovered.is_none());
        assert!(hover_local.is_none());
        assert!(!expanded.contains("tools"));
        assert!(!expanded.contains("orphan"));
        assert!(pending_scroll.is_none());

        window
            .update(cx, |host, _, cx| {
                host.panel.update(cx, |panel, cx| {
                    panel.selected_stone = Some("dialogue".into());
                    panel.hovered_stone = Some("dialogue".into());
                    panel.hover_local = Some((5.0, 5.0));
                    panel.expanded.insert("dialogue".into());
                    panel.pending_reveal = Some("mcp-0".into());
                    panel.pending_scroll = Some("dialogue".into());
                    panel.scroll.set_offset(point(px(0.0), px(-60.0)));
                    panel.reveal_section("conversation", cx);
                })
            })
            .unwrap();
        state.update(cx, |state, cx| {
            state.selected_chat = Some("other-chat".into());
            cx.notify();
        });
        visual.run_until_parked();
        let (selected, hovered, hover_local, expanded, pending, pending_scroll) =
            panel_snapshot(cx, &window);
        assert!(selected.is_none());
        assert!(hovered.is_none());
        assert!(hover_local.is_none());
        assert!(expanded.is_empty());
        assert!(pending.is_none());
        assert!(pending_scroll.is_none());
        let (cache_snapshot, offset) = cx.read(|cx| {
            let panel = window.read(cx).unwrap().panel.read(cx);
            (
                panel
                    .report_cache
                    .as_ref()
                    .map(|cache| cache.snapshot.clone()),
                panel.scroll.offset(),
            )
        });
        assert!(cache_snapshot.is_some());
        assert_eq!(offset, point(px(0.0), px(0.0)));
    }

    #[gpui::test]
    fn preparing_empty_and_boundary_panels_keep_a_coherent_frame(cx: &mut TestAppContext) {
        use holt_proto::ChatContextEntryKind as Kind;
        let _locale = crate::i18n::tests::locale_lock();
        let empty_usage = usage_for(
            holt_proto::ChatContextSnapshot {
                model: "gpt-test".into(),
                loading_mcp_servers: vec![
                    "figma-design-server".into(),
                    "linear-work-issues".into(),
                    "very-long-mcp-server-name-that-must-truncate".into(),
                ],
                preview: true,
                entries: vec![ctx_entry(
                    "system",
                    Kind::SystemPrompt,
                    None,
                    0,
                    "system with zero estimated tokens",
                    Vec::new(),
                )],
                ..Default::default()
            },
            Occupancy {
                tokens: 0,
                window: None,
                estimated: true,
            },
        );
        let mounted = mount_report(cx, None, 300.0, 420.0);
        let state = mounted.state;
        let window = mounted.window;
        let mut visual = mounted.visual;
        cx.run_until_parked();
        assert!(visual.debug_bounds("context-usage-empty").is_some());
        assert!(visual.debug_bounds("context-usage-preparing").is_some());
        assert!(visual.debug_bounds("context-usage-garden").is_none());

        state.update(cx, |state, cx| {
            state.chat_usage = Some(empty_usage);
            cx.notify();
        });
        visual.run_until_parked();
        assert!(visual.debug_bounds("context-usage-summary").is_some());
        assert!(visual.debug_bounds("context-usage-mcp-loading").is_some());
        assert!(visual.debug_bounds("context-usage-garden").is_some());
        assert!(visual.debug_bounds("context-usage-garden-empty").is_some());
        assert!(visual.debug_bounds("context-usage-empty").is_none());

        for (width, height) in [(260.0, 360.0), (900.0, 300.0)] {
            visual.simulate_resize(gpui::size(px(width), px(height)));
            visual.run_until_parked();
            assert!(visual.debug_bounds("context-usage-mcp-loading").is_some());
            assert!(visual.debug_bounds("context-usage-scroll").is_some());
            assert!(visual.debug_bounds("context-usage-garden").is_some());
        }
        let _ = window;
    }

    #[test]
    fn polish_aggregates_mcp_ranks_glyphs_plurals_and_unreported_gap() {
        let _locale = crate::i18n::tests::locale_lock();
        let palette = KansoPalette::from_theme(&Theme::dark());
        let report = ContextUsagePanel::build_report(
            &rich_snapshot(),
            &Occupancy {
                tokens: 5_000,
                window: Some(200_000),
                estimated: false,
            },
            &palette,
        );
        let mcp = report.stone_by_id("mcp").expect("mcp stone");
        assert_eq!(mcp.title, "MCP · 2 servers");
        assert_eq!(mcp.hint, "1/2 loaded");
        let sys_rules = report.stone_by_id("sys_rules").expect("sys_rules stone");
        assert_eq!(sys_rules.hint, "System prompt · 1 rule · 1 skill");
        let tools = report.stone_by_id("tools").expect("tools stone");
        assert_eq!(tools.short, "Tools");

        // Strictly order-preserving weights and top-3 glyphs only.
        let mut active: Vec<&GardenStone> = report.stones.iter().filter(|s| !s.is_free).collect();
        active.sort_by_key(|a| std::cmp::Reverse(a.tokens));
        for pair in active.windows(2) {
            if pair[0].tokens > pair[1].tokens {
                assert!(pair[0].visual_weight > pair[1].visual_weight);
            }
        }
        assert_eq!(active[0].glyph, StoneGlyph::Solid);
        assert_eq!(active[1].glyph, StoneGlyph::Half);
        assert_eq!(active[2].glyph, StoneGlyph::Hollow);
        for rest in &active[3..] {
            assert_eq!(rest.glyph, StoneGlyph::None);
        }

        // Singular counts in en-US.
        let find_sub = |id: &str| {
            report
                .row_by_id(id)
                .and_then(|r| r.sub.as_deref())
                .unwrap_or("")
        };
        assert_eq!(find_sub("shell"), "1 output");
        assert_eq!(find_sub("files"), "1 result");
        assert_eq!(find_sub("dialogue"), "1 turn");
        assert_eq!(find_sub("rules"), "1 file");
        assert_eq!(find_sub("skills"), "1 skill");
        assert_eq!(find_sub("tools"), "2 tools");

        // Unreported gap threshold and tiny non-zero summary percentage.
        assert_eq!(unreported_gap(20_600, 20_600), None);
        assert_eq!(unreported_gap(21_600, 20_600), Some(1_000));
        assert_eq!(unreported_gap(81_000, 20_600), Some(60_400));
        let (tiny_pct, _, _) = summary_occupancy_parts(
            &Occupancy {
                tokens: 400,
                window: Some(1_000_000),
                estimated: false,
            },
            None,
        );
        assert_eq!(tiny_pct.as_deref(), Some("<0.1%"));

        // Default Holt card swatch differentiates tools from conversation.
        let holt = Theme::dark_with_accent(AccentColor::Holt);
        let tools_share = ContextCategoryShare {
            key: "tools",
            label: "Tools".into(),
            tokens: 100,
            color: category_color("tools", &holt),
        };
        assert_ne!(card_display_color(&tools_share, &holt), holt.accent);
    }

    #[gpui::test]
    fn escape_clears_selected_stone_after_stone_click(cx: &mut TestAppContext) {
        let _locale = crate::i18n::tests::locale_lock();
        let mounted = mount_report(
            cx,
            Some(usage_for(
                rich_snapshot(),
                Occupancy {
                    tokens: 5000,
                    window: Some(1_000_000),
                    estimated: false,
                },
            )),
            520.0,
            900.0,
        );
        let window = mounted.window;
        let mut visual = mounted.visual;
        cx.run_until_parked();
        let shell_point = garden_cell_point(cx, &window, "shell");
        visual.simulate_click(shell_point, Default::default());
        visual.run_until_parked();
        let (selected, _, _, _, _, _) = panel_snapshot(cx, &window);
        assert_eq!(selected.as_deref(), Some("shell"));
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        let (selected, _, _, _, _, _) = panel_snapshot(cx, &window);
        assert!(selected.is_none(), "escape clears selected_stone");
    }
}
