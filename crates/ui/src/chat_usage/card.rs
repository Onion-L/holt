//! The usage ring and its card: the window occupancy read off the chat's
//! `ChatUsage` frame, the ring beside the branch chip, the pinned card with
//! its category bar and rows, and the formatting the summary and report
//! share (`percent`, `estimated_mark`, `cache_hit_rate`). The card reads the
//! frame and the snapshot's categories only — it never builds the report.

use super::*;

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
    pub(super) fn fraction(&self) -> f32 {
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
pub(super) fn estimated_mark(estimated: bool) -> &'static str {
    if estimated { "≈" } else { "" }
}

/// Returns the unaccounted token gap when headline occupancy noticeably
/// exceeds the itemized entry sum (`>= 100` tokens or `>= 1%` of occupancy).
pub(super) fn unreported_gap(occupancy_tokens: u64, entries_total: u64) -> Option<u64> {
    let gap = occupancy_tokens.saturating_sub(entries_total);
    if gap == 0 {
        return None;
    }
    let ratio = gap as f64 / occupancy_tokens.max(1) as f64;
    (gap >= 100 || entries_total == 0 || ratio >= 0.01).then_some(gap)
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
pub(super) fn occupancy_ring(fraction: f32, theme: &Theme) -> AnyElement {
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
pub(super) fn card_display_color(category: &ContextCategoryShare, theme: &Theme) -> Hsla {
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

#[cfg(test)]
mod tests;
