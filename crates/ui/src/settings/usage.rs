//! The Usage settings page (usage-overview spec, tickets 02+): the
//! device-level usage aggregate from one unary `UsageStats` call, read
//! fresh on every entry. The page reads top-down: the header's count
//! line and range switcher; the Total tokens hero with the metric card
//! beside it; the Daily usage bar chart; the year-long Activity
//! heatmap; and the By model / By project Breakdown table.
//! Everything on the page is read-only: the only controls that touch
//! the engine reload the same aggregate. Reloads never blank the page:
//! a range switch or refresh dims the stale view under a header
//! spinner until the fresh reply lands; only a first load drops to
//! skeletons.
//!
//! The chart is gpui self-drawn over the shared day axis: one bar per
//! day in the accent hue, over one hairline gridline per Y rung.
//! Hovering a day washes its column and pins the day readout inside the
//! plot over that day's own slot — instant, and it never escapes over
//! the gutter or the content below. The heatmap is the same readout
//! idea over a DOM grid of cells: every day is its own hover target.

use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;

use chrono::Datelike;
use gpui::{
    AnyElement, Bounds, Context, Entity, Hsla, IntoElement, Render, SharedString, Task, Window,
    canvas, div, point, prelude::*, px, size,
};
use holt_proto::UsageStatsReply;
use holt_rpc::methods;

use crate::{
    chat_usage::percent,
    i18n::t,
    icons, loaders,
    popover::{self, Loadable},
    state::AppState,
    theme::Theme,
    token_display::{compact_tokens, compact_tokens_precise},
};

use super::widgets;

/// The offered ranges, and the range the page opens on.
pub(crate) const RANGES: [u32; 3] = [7, 30, 90];
pub(crate) const DEFAULT_RANGE: u32 = 30;

/// The chart block's fixed height; the day columns and the canvas share it.
/// Tall enough that a day reads as a column, not a splinter — the
/// reference chart's proportions.
const CHART_HEIGHT: f32 = 260.0;
/// Day tooltips appear faster than the 350ms hover cards: scanning across
/// thirty columns should read each day without slowing to a crawl.
const DAY_TOOLTIP_DELAY: Duration = Duration::from_millis(150);
/// The pinned day readout's width: air for a model id without reading as
/// a panel pasted over the chart.
const READOUT_WIDTH: f32 = 210.0;

/// A `YYYY-MM-DD` bucket key as the axis prints it: "Sep 16". An
/// unparsable date (never the engine's shape) prints as-is.
fn short_date(date: &str) -> String {
    chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
        .map(|parsed| parsed.format("%b %-d").to_string())
        .unwrap_or_else(|_| date.to_string())
}

/// The header's count line, spec shape: "N chats · last N days".
fn header_count_text(chat_count: u64, days: u32) -> String {
    t!(
        "settings_providers_usage.usage.header_count",
        chats = chat_count,
        days = days
    )
    .into_owned()
}

/// The hero Total's caption: the exact count, comma-separated, so the
/// headline's precision is on the page (the compact value never shows
/// past three significant figures) instead of a hover away.
fn exact_tokens(tokens: u64) -> String {
    let digits = tokens.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// The Y scale's rung step: the smallest of 1/2/2.5/5 × 10^k that clears
/// a quarter of the peak — the reference chart's clean round rung values
/// (0 · 50M · 100M · 150M · 200M), never a raw "136.1M" mid-rung.
fn nice_step(peak: u64) -> f64 {
    let target = peak as f64 / 4.0;
    let magnitude = 10f64.powf(target.max(1.0).log10().floor());
    for mantissa in [1.0, 2.0, 2.5, 5.0, 10.0] {
        let step = mantissa * magnitude;
        // 2.5 only while it stays a whole token count — a sub-token rung
        // would print a fraction.
        if step >= target && (mantissa != 2.5 || magnitude >= 10.0) {
            return step;
        }
    }
    magnitude * 10.0
}

/// The Y rungs bottom-up: zero, the step, … a top rung at or above the
/// peak. The last value is the chart's ceiling — bars and gridlines both
/// divide by it, so the top rung is always the highest gridline.
fn scale_rungs(peak: u64) -> Vec<u64> {
    let step = nice_step(peak);
    let count = ((peak as f64 / step).ceil() as u64).max(1);
    (0..=count)
        .map(|rung| (rung as f64 * step).round() as u64)
        .collect()
}

/// X labels print under their own bar slot; a label needs a few character
/// widths of slot, so dense ranges label every Nth day — anchored to the
/// range's last day, so today never goes unlabeled.
fn label_stride(days: usize) -> usize {
    if days <= 14 {
        1
    } else {
        (days as f32 / 12.0).ceil() as usize
    }
}

/// The title row: the page name at headline size — the reference design's
/// masthead.
fn title_row(theme: &Theme) -> gpui::Div {
    div().flex().flex_row().items_center().gap(px(10.0)).child(
        div()
            .text_size(crate::typography::ui_rems(20.0))
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .text_color(theme.text)
            .child(t!("settings_providers_usage.usage.page_title")),
    )
}

/// A bordered pill holding switch segments — the range switcher and the
/// Breakdown tabs share this one shape.
fn segmented_control(children: Vec<AnyElement>, theme: &Theme) -> gpui::Div {
    div()
        .flex_none()
        .h(px(26.0))
        .px(px(3.0))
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

/// One segment inside a [`segmented_control`]: the active option carries
/// a wash fill and full-weight text, the rest are quiet switches. The
/// caller attaches `.on_click` to the inactive ones.
fn segment(
    id: SharedString,
    selector: String,
    label: SharedString,
    active: bool,
    theme: &Theme,
) -> gpui::Stateful<gpui::Div> {
    let hover_text = theme.text;
    let mut chip = div()
        .id(id)
        .debug_selector(move || selector)
        .flex_none()
        .h(px(20.0))
        .px(px(8.0))
        .flex()
        .items_center()
        .rounded(px(5.0))
        .text_size(crate::typography::ui_rems(11.5))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(if active { theme.text } else { theme.text_muted });
    if active {
        chip = chip.bg(theme.ink(0.12));
    } else {
        chip = chip
            .cursor_pointer()
            .hover(move |state| state.text_color(hover_text));
    }
    chip.child(label)
}

// ---------------------------------------------------------------------------
// The summary model: the reply folded into what the summary area prints
// ---------------------------------------------------------------------------

/// One model's chart-ready series. `id` names the model in the readout,
/// `tokens` is the range total, `per_day` the gross tokens per day —
/// aligned with [`Summary::dates`] by construction (padded or truncated
/// there, so a lagging series can never skew a day total).
#[derive(Debug, Clone, PartialEq, Eq)]
struct ChartSeries {
    id: String,
    tokens: u64,
    per_day: Vec<u64>,
}

/// The summary area's whole input, folded once per render: the grand
/// total, the shared day axis, and the series in the reply's own order —
/// total descending, which is the readout's row order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct Summary {
    grand_total: u64,
    dates: Vec<String>,
    series: Vec<ChartSeries>,
}

impl Summary {
    /// One day's total — the number the bar height and the readout's
    /// Total row both print, so the readout always matches the picture.
    fn day_total(&self, day: usize) -> u64 {
        self.series
            .iter()
            .map(|series| series.per_day.get(day).copied().unwrap_or(0))
            .sum()
    }

    /// The Y scale's input: the tallest day total. Floored at 1 so an
    /// all-zero window still divides.
    fn peak_day(&self) -> u64 {
        (0..self.dates.len())
            .map(|day| self.day_total(day))
            .max()
            .unwrap_or(0)
            .max(1)
    }

    /// The readout's rows for one day: models with their day tokens, in
    /// the reply's total-descending order.
    fn day_rows(&self, day: usize) -> Vec<(String, u64)> {
        self.series
            .iter()
            .map(|series| {
                (
                    series.id.clone(),
                    series.per_day.get(day).copied().unwrap_or(0),
                )
            })
            .collect()
    }
}

/// Fold the reply once: the day axis comes off the first series (the
/// engine zero-fills every series to the same length), each series' total
/// is its own per-day sum, and the grand total sums the visible-by-default
/// set.
fn fold_summary(reply: &UsageStatsReply) -> Summary {
    let width = reply
        .models
        .first()
        .map(|series| series.days.len())
        .unwrap_or(0);
    let dates = reply
        .models
        .first()
        .map(|series| {
            series
                .days
                .iter()
                .map(|day| day.date.clone())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let series: Vec<ChartSeries> = reply
        .models
        .iter()
        .map(|model| {
            let mut per_day: Vec<u64> = model.days.iter().map(|day| day.tokens).collect();
            per_day.resize(width, 0);
            ChartSeries {
                tokens: per_day.iter().sum(),
                id: format!("{}/{}", model.provider, model.model),
                per_day,
            }
        })
        .collect();
    let grand_total = series.iter().map(|series| series.tokens).sum();
    Summary {
        grand_total,
        dates,
        series,
    }
}

// ---------------------------------------------------------------------------
// The metric tiles
// ---------------------------------------------------------------------------

/// One tile's printed state: the compact value on the tile, a finer
/// compact echo on hover. Raw digits never print — the tooltip must not
/// grow with the counts it spells. `id` is the tile's stable element-id
/// slug (the label translates; the id must not).
#[derive(Debug, Clone, PartialEq, Eq)]
struct MetricTile {
    id: &'static str,
    label: Cow<'static, str>,
    value: String,
    detail: String,
}

/// The range metrics — six, minus Cache write when no usage in range
/// reported one (OpenAI-compatible providers never do). Token tiles print
/// [`compact_tokens`], echoed one
/// decimal finer on hover; Cache hit prints the engine's own rate — the
/// one computed with cache writes out of the denominator — and names the
/// compact fraction on hover; Active days names its range.
fn metric_tiles(reply: &UsageStatsReply) -> Vec<MetricTile> {
    let totals = &reply.totals;
    let token_tile = |id: &'static str, label: Cow<'static, str>, tokens: u64| MetricTile {
        id,
        label,
        value: compact_tokens(tokens),
        detail: t!(
            "settings_providers_usage.usage.tokens_count",
            count = compact_tokens_precise(tokens)
        )
        .into_owned(),
    };
    let mut tiles = vec![
        token_tile(
            "input",
            t!("settings_providers_usage.usage.metric_input"),
            totals.input,
        ),
        token_tile(
            "output",
            t!("settings_providers_usage.usage.metric_output"),
            totals.output,
        ),
        token_tile(
            "cache-read",
            t!("settings_providers_usage.usage.metric_cache_read"),
            totals.cache_read,
        ),
    ];
    if totals.cache_write > 0 {
        tiles.push(token_tile(
            "cache-write",
            t!("settings_providers_usage.usage.metric_cache_write"),
            totals.cache_write,
        ));
    }
    tiles.push(MetricTile {
        id: "cache-hit",
        label: t!("settings_providers_usage.usage.metric_cache_hit"),
        value: totals.cache_hit.map_or_else(|| "—".to_string(), percent),
        detail: t!(
            "settings_providers_usage.usage.metric_cache_hit_detail",
            read = compact_tokens_precise(totals.cache_read),
            prompt = compact_tokens_precise(totals.input + totals.cache_read)
        )
        .into_owned(),
    });
    tiles.push(MetricTile {
        id: "active-days",
        label: t!("settings_providers_usage.usage.metric_active_days"),
        value: totals.active_days.to_string(),
        detail: t!(
            "settings_providers_usage.usage.metric_active_days_detail",
            active = totals.active_days,
            days = reply.days
        )
        .into_owned(),
    });
    tiles
}

// ---------------------------------------------------------------------------
// The Activity heatmap (ticket 04)
// ---------------------------------------------------------------------------

/// The heatmap cell geometry: 13px squares, the columns spreading to
/// fill the content width (justify-between absorbs the slack into the
/// gaps, so the grid hugs both page edges like the reference).
const HEAT_CELL: f32 = 13.0;
const HEAT_GAP: f32 = 3.0;
/// The weekday-label gutter left of the grid; the month-label row indents
/// by the same amount so labels sit over their columns.
const HEAT_GUTTER: f32 = 30.0;
/// One placed heatmap cell: a day's tokens plus where it sits in the
/// 7-row grid — columns are weeks, rows are weekdays, Sunday first.
struct HeatCell {
    date: chrono::NaiveDate,
    tokens: u64,
    col: usize,
    row: usize,
}

/// The placed grid: the engine's fixed 365 local-day buckets ending
/// today, wrapped onto whole weeks. `cols` is 53 for every weekday the
/// year can start on.
struct HeatmapGrid {
    cells: Vec<HeatCell>,
    cols: usize,
}

/// Wrap the reply's buckets onto the Sunday-first grid. The buckets
/// arrive oldest-first ending today, so the first day's weekday sets the
/// leading offset; an unparsable date (never the engine's shape) drops
/// its cell rather than failing the whole grid.
fn fold_heatmap(reply: &UsageStatsReply) -> HeatmapGrid {
    // One unparsable date would shift every later cell onto the wrong
    // weekday row, so a single bad bucket empties the grid instead of
    // quietly corrupting it (never the engine's shape).
    let Some(mut days): Option<Vec<(chrono::NaiveDate, u64)>> = reply
        .heatmap
        .iter()
        .map(|day| {
            Some((
                chrono::NaiveDate::parse_from_str(&day.date, "%Y-%m-%d").ok()?,
                day.tokens,
            ))
        })
        .collect()
    else {
        return HeatmapGrid {
            cells: Vec::new(),
            cols: 0,
        };
    };
    let offset = days
        .first()
        .map(|(date, _)| date.weekday().num_days_from_sunday() as usize)
        .unwrap_or(0);
    let cells: Vec<HeatCell> = days
        .drain(..)
        .enumerate()
        .map(|(index, (date, tokens))| {
            let spot = offset + index;
            HeatCell {
                date,
                tokens,
                col: spot / 7,
                row: spot % 7,
            }
        })
        .collect();
    let cols = cells.last().map_or(0, |last| last.col + 1);
    HeatmapGrid { cells, cols }
}

/// The color level 0..=4: the empty shade until a day has tokens, then
/// quarters of the year's peak (ceiling, so any token beats the empty
/// shade and the peak itself reaches the top).
fn heatmap_level(tokens: u64, peak: u64) -> usize {
    if tokens == 0 || peak == 0 {
        0
    } else {
        ((4.0 * tokens as f64 / peak as f64).ceil() as usize).clamp(1, 4)
    }
}

/// The five shades of the scale, empty → peak — and of the Less→More
/// legend, which shows them in the same order.
fn heatmap_cell_color(level: usize, theme: &Theme) -> Hsla {
    match level {
        0 => theme.ink(0.06),
        _ => theme.accent.opacity([0.28, 0.55, 0.8, 1.0][level - 1]),
    }
}

/// A cell's hover copy: compact count + short date, the chart readout's
/// voice — a raw digit soup ("114891") is exactly what hover should
/// spare the reader.
fn heatmap_tooltip(cell: &HeatCell) -> String {
    t!(
        "settings_providers_usage.usage.heat_tooltip",
        count = compact_tokens(cell.tokens),
        date = cell.date.format("%b %-d, %Y")
    )
    .into_owned()
}

/// Month labels over the grid, GitHub's rule: a column is labeled when
/// the month of its days changes, reading each column top-down — so the
/// leading partial month labels column 0, and a month starting mid-week
/// labels the column containing its 1st.
fn heatmap_month_labels(grid: &HeatmapGrid) -> Vec<(usize, String)> {
    let mut labels = Vec::new();
    let mut current: Option<(i32, u32)> = None;
    for col in 0..grid.cols {
        for cell in grid.cells.iter().filter(|cell| cell.col == col) {
            let month = (cell.date.year(), cell.date.month());
            if Some(month) != current {
                labels.push((col, cell.date.format("%b").to_string()));
                current = Some(month);
                break;
            }
        }
    }
    labels
}

/// Which detail table the Breakdown block shows. By model is the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum BreakdownTab {
    #[default]
    Models,
    Projects,
}

/// One Breakdown table row: the engine's total-descending order, with the
/// three token columns the table prints beside the aggregate.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BreakdownEntry {
    name: String,
    input: u64,
    cache_read: u64,
    output: u64,
    tokens: u64,
}

/// One fixed table track: the numeric columns line up header-to-row, while
/// the name column takes the remaining width.
const TABLE_NUM_WIDTH: f32 = 92.0;

/// Fold the active tab's rows once per render. Zero-total rows drop out —
/// a row of nothing would read as a glitch.
fn fold_breakdown(reply: &UsageStatsReply, tab: BreakdownTab) -> Vec<BreakdownEntry> {
    match tab {
        BreakdownTab::Models => reply
            .by_model
            .iter()
            .filter(|row| row.total > 0)
            .map(|row| BreakdownEntry {
                name: format!("{}/{}", row.provider, row.model),
                input: row.input,
                cache_read: row.cache_read,
                output: row.output,
                tokens: row.total,
            })
            .collect(),
        BreakdownTab::Projects => reply
            .by_project
            .iter()
            .filter(|group| group.total > 0)
            .map(|group| BreakdownEntry {
                name: group.path.clone().unwrap_or_else(|| {
                    t!("settings_providers_usage.usage.deleted_chats").into_owned()
                }),
                input: group.input,
                cache_read: group.cache_read,
                output: group.output,
                tokens: group.total,
            })
            .collect(),
    }
}

/// The table's integer share, rounded like the reference chart — tiny
/// shares read as "0%", never a decimal.
fn breakdown_percent(tokens: u64, grand: u64) -> u64 {
    if grand == 0 {
        0
    } else {
        ((tokens as f64 / grand as f64) * 100.0).round() as u64
    }
}

pub struct UsagePage {
    state: Entity<AppState>,
    days: u32,
    stats: Loadable<UsageStatsReply>,
    task: Option<Task<()>>,
    /// The Breakdown block's tab. It survives a reload: the tab is a view
    /// preference, and flipping back to By model on every refresh would
    /// fight the reader.
    breakdown_tab: BreakdownTab,
    /// The hovered day column — pins the readout card over its slot and
    /// washes the column. Ephemeral; a reload can leave it past the axis,
    /// so render filters it against the day count.
    hover_day: Option<usize>,
    /// True while a reload is in flight over existing data: the stale
    /// reply stays on screen dimmed with a spinner in the header, instead
    /// of the page blanking to skeletons.
    reloading: bool,
    /// The range the on-screen reply actually answers — the count line
    /// names this, not the pending selection, so the text never claims a
    /// window the numbers don't cover.
    loaded_days: u32,
}

impl UsagePage {
    pub fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let mut page = Self {
            state,
            days: DEFAULT_RANGE,
            stats: Loadable::Idle,
            task: None,
            breakdown_tab: BreakdownTab::default(),
            hover_day: None,
            reloading: false,
            loaded_days: DEFAULT_RANGE,
        };
        page.load(cx);
        page
    }

    /// One fresh `UsageStats` call for the current range. Every reload —
    /// entry, range switch, refresh — runs through here and drops the
    /// previous call. A reload over existing data keeps that data on
    /// screen dimmed until the fresh reply lands — only a first load (or
    /// a retry off an error) drops to skeletons.
    fn load(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.stats, Loadable::Ready(_)) {
            self.stats = Loadable::Loading;
        }
        self.reloading = true;
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.stats = Loadable::Error(crate::state::engine_not_connected().into());
            self.reloading = false;
            return;
        };
        let days = self.days;
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(methods::USAGE_STATS, serde_json::json!({ "days": days }))
                .await;
            this.update(cx, |page, cx| {
                page.reloading = false;
                page.loaded_days = days;
                page.stats = match result {
                    Ok(value) => serde_json::from_value(value)
                        .map(Loadable::Ready)
                        .unwrap_or_else(|error| Loadable::Error(error.to_string())),
                    // UnknownMethod is version skew: name it, never a
                    // "restart the app" instruction.
                    Err(holt_rpc::RpcError::UnknownMethod(_)) => Loadable::Error(
                        t!("settings_providers_usage.usage.version_skew").into_owned(),
                    ),
                    Err(error) => Loadable::Error(error.to_string()),
                };
                cx.notify();
            })
            .ok();
        }));
    }

    /// Switch the range: a fresh RPC for the new window, never a re-filter
    /// of the old reply. Selecting the range already shown is a no-op.
    fn set_days(&mut self, days: u32, cx: &mut Context<Self>) {
        if days == self.days {
            return;
        }
        self.days = days;
        self.load(cx);
    }

    /// The refresh button: re-run the same range through a fresh reload.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.load(cx);
    }

    /// Switch the Breakdown card.
    fn set_breakdown_tab(&mut self, tab: BreakdownTab, cx: &mut Context<Self>) {
        if self.breakdown_tab != tab {
            self.breakdown_tab = tab;
            cx.notify();
        }
    }

    /// The normal state's top bar: the count line on the left, the range
    /// switcher and refresh on the right. The count line names the range
    /// the on-screen reply answers — while a reload is in flight it keeps
    /// naming the stale window, never the pending one. A reload swaps the
    /// refresh icon for the working spinner; the button stays clickable.
    fn render_header(
        &self,
        reply: &UsageStatsReply,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let theme = Theme::of(cx).clone();
        let tooltip = SharedString::from(t!("settings_providers_usage.usage.refresh_tooltip"));
        div()
            .id("usage-header")
            .debug_selector(|| "usage-header".into())
            .mt(px(20.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(
                div()
                    .id("usage-count-line")
                    .debug_selector(|| "usage-count-line".into())
                    .flex_1()
                    .min_w_0()
                    .text_size(crate::typography::ui_rems(13.0))
                    .text_color(theme.text_muted)
                    .child(SharedString::from(header_count_text(
                        reply.chat_count,
                        self.loaded_days,
                    ))),
            )
            .child(segmented_control(
                RANGES
                    .map(|days| self.range_chip(&theme, days, cx))
                    .into_iter()
                    .collect(),
                &theme,
            ))
            .child(
                div()
                    .id("usage-refresh")
                    .debug_selector(|| "usage-refresh".into())
                    .flex_none()
                    .h(px(24.0))
                    .px(px(8.0))
                    .flex()
                    .items_center()
                    .rounded(px(6.0))
                    .text_color(theme.text_muted)
                    .cursor_pointer()
                    .hover(|state| state.bg(crate::theme::wash(0.06)).text_color(theme.text))
                    .on_click(cx.listener(|page, _, _, cx| page.refresh(cx)))
                    .tooltip(move |_, cx| {
                        cx.new(|_| crate::popover::TextTooltip(tooltip.clone()))
                            .into()
                    })
                    .child(if self.reloading {
                        div()
                            .debug_selector(|| "usage-refresh-spinner".into())
                            .child(loaders::gradient_spinner(
                                "usage-refresh-spinner",
                                &theme,
                                3.0,
                                cx.entity_id(),
                                cx,
                            ))
                            .into_any_element()
                    } else {
                        icons::icon(icons::REFRESH)
                            .size(px(14.0))
                            .into_any_element()
                    }),
            )
    }

    /// One range segment inside the header's switcher. The active range
    /// carries the fill; the others are quiet switches.
    fn range_chip(&self, theme: &Theme, days: u32, cx: &Context<Self>) -> gpui::AnyElement {
        let active = self.days == days;
        let mut chip = segment(
            SharedString::from(format!("usage-range-{days}")),
            format!("usage-range-{days}"),
            SharedString::from(format!("{days}d")),
            active,
            theme,
        );
        if !active {
            chip = chip.on_click(cx.listener(move |page, _, _, cx| page.set_days(days, cx)));
        }
        chip.into_any_element()
    }

    /// The error state: the headline strip, the specific reason, and Retry —
    /// a full reload of the current range.
    fn render_error(&self, error: &str, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let theme = Theme::of(cx).clone();
        div()
            .id("usage-error")
            .debug_selector(|| "usage-error".into())
            .mt(px(16.0))
            .flex()
            .flex_col()
            .items_start()
            .gap(px(10.0))
            .child(widgets::error_strip(
                &theme,
                t!("settings_providers_usage.usage.error_title"),
            ))
            .child(
                div()
                    .text_size(crate::typography::ui_rems(12.0))
                    .text_color(theme.text_muted)
                    .child(SharedString::from(error.to_string())),
            )
            .child(
                widgets::ghost_action(&theme)
                    .id("usage-retry")
                    .debug_selector(|| "usage-retry".into())
                    .border_1()
                    .border_color(theme.border)
                    .hover(|style| widgets::ghost_hover(&theme, style))
                    .on_click(cx.listener(|page, _, _, cx| page.refresh(cx)))
                    .child(t!("settings_providers_usage.usage.retry")),
            )
    }

    /// The empty state (a fresh install): no usage anywhere on the device —
    /// normal, not an error.
    fn render_empty(&self, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let theme = Theme::of(cx).clone();
        div()
            .id("usage-empty")
            .debug_selector(|| "usage-empty".into())
            .mt(px(24.0))
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(
                div()
                    .text_size(crate::typography::ui_rems(12.5))
                    .text_color(theme.text)
                    .child(t!("settings_providers_usage.usage.empty_title")),
            )
            .child(
                div()
                    .text_size(crate::typography::ui_rems(12.5))
                    .text_color(theme.text_muted)
                    .child(t!("settings_providers_usage.usage.empty_detail")),
            )
    }

    /// The Daily usage section under the hero: the section label over
    /// the bar chart.
    fn render_summary(
        &self,
        reply: &UsageStatsReply,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let theme = Theme::of(cx).clone();
        let summary = Arc::new(fold_summary(reply));
        let rungs = Arc::new(scale_rungs(summary.peak_day()));
        div()
            .id("usage-summary")
            .debug_selector(|| "usage-summary".into())
            .mt(px(32.0))
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(widgets::section_label(
                &theme,
                t!("settings_providers_usage.usage.daily_usage"),
            ))
            .child(self.render_chart(&summary, rungs, &theme, cx))
    }

    /// The bar chart: the canvas, one hover column per day, and the
    /// hovered day's pinned readout, over a shared Y gutter, with one
    /// date label under its own day slot. A range with no usage anywhere
    /// renders as one quiet placeholder instead of an empty grid.
    fn render_chart(
        &self,
        summary: &Arc<Summary>,
        rungs: Arc<Vec<u64>>,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let days = summary.dates.len();
        let stride = label_stride(days);
        // No usage in the whole reply: an empty grid with "0 / 1" rungs
        // reads as a glitch, so the plot collapses to one quiet line.
        if summary.grand_total == 0 {
            return div()
                .id("usage-chart")
                .debug_selector(|| "usage-chart".into())
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .debug_selector(|| "usage-chart-empty".into())
                        .h(px(CHART_HEIGHT))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(crate::typography::ui_rems(12.0))
                        .text_color(theme.text_faint)
                        .child(t!("settings_providers_usage.usage.no_usage_range")),
                );
        }
        div()
            .id("usage-chart")
            .debug_selector(|| "usage-chart".into())
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(6.0))
                    // Y gutter: one label per rung, the top rung first.
                    .child(
                        div()
                            .flex_none()
                            .w(px(HEAT_GUTTER))
                            .h(px(CHART_HEIGHT))
                            .flex()
                            .flex_col()
                            .items_end()
                            .justify_between()
                            .text_size(crate::typography::ui_rems(10.0))
                            .text_color(theme.text_faint)
                            .children(
                                rungs
                                    .iter()
                                    .rev()
                                    .map(|rung| SharedString::from(compact_tokens(*rung))),
                            ),
                    )
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .h(px(CHART_HEIGHT))
                            .child(bar_chart(summary, rungs, theme))
                            .child(
                                div()
                                    .absolute()
                                    .inset_0()
                                    .flex()
                                    .children((0..days).map(|day| self.day_column(day, theme, cx))),
                            )
                            // The pinned readout rides ABOVE the hover
                            // columns, but carries no interaction handlers,
                            // so it never steals their pointer.
                            .children(self.day_readout_overlay(summary, days, theme)),
                    ),
            )
            .child(
                // X labels: one slot per day, matching the bar slots; dense
                // ranges label every stride-th day, anchored to the last.
                div()
                    .flex()
                    .flex_row()
                    .gap(px(6.0))
                    .child(div().flex_none().w(px(HEAT_GUTTER)))
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .flex_row()
                            .text_size(crate::typography::ui_rems(10.0))
                            .text_color(theme.text_faint)
                            .children((0..days).map(|day| {
                                let labeled = (days - 1 - day).is_multiple_of(stride);
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .justify_center()
                                    // The label overflows its slot on ONE
                                    // line — a narrow slot must never wrap
                                    // it into stacked characters.
                                    .whitespace_nowrap()
                                    .when(self.hover_day == Some(day), |slot| {
                                        slot.text_color(theme.text)
                                    })
                                    .when(labeled, |slot| {
                                        let date =
                                            summary.dates.get(day).cloned().unwrap_or_default();
                                        slot.child(SharedString::from(
                                            short_date(&date).to_uppercase(),
                                        ))
                                    })
                            })),
                    ),
            )
    }

    /// One day's hover column — the full-height strip over that day's
    /// slice of the axis. Hovering washes the column and pins the day
    /// readout over the slot; leaving clears it only if it still owns the
    /// readout (adjacent columns' enter/leave can land out of order).
    fn day_column(
        &self,
        day: usize,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        div()
            .id(SharedString::from(format!("usage-day-{day}")))
            .debug_selector(move || format!("usage-day-{day}"))
            .flex_1()
            .h_full()
            .cursor_default()
            .when(self.hover_day == Some(day), |col| col.bg(theme.ink(0.05)))
            .on_hover(cx.listener(move |page, hovered: &bool, _, cx| {
                if *hovered {
                    page.hover_day = Some(day);
                } else if page.hover_day == Some(day) {
                    page.hover_day = None;
                }
                cx.notify();
            }))
    }

    /// The hovered day's readout, pinned inside the plot over that day's
    /// own slot — centered on it, clamped to the plot's edges so it never
    /// escapes over the Y gutter or onto the content below.
    fn day_readout_overlay(
        &self,
        summary: &Arc<Summary>,
        days: usize,
        theme: &Theme,
    ) -> Option<AnyElement> {
        let day = self.hover_day.filter(|day| *day < days)?;
        let mut slot = div()
            .absolute()
            .top_0()
            .bottom_0()
            .left(gpui::relative(day as f32 / days as f32))
            .right(gpui::relative(1.0 - (day + 1) as f32 / days as f32))
            .flex()
            .items_start()
            .child(self.day_readout(summary, day, theme));
        slot = if day == 0 {
            slot.justify_start()
        } else if day == days - 1 {
            slot.justify_end()
        } else {
            slot.justify_center()
        };
        Some(slot.into_any_element())
    }

    /// The pinned day readout: the date, one row per model with usage that
    /// day (zero days drop out), and the day's Total. Compact counts,
    /// unlike the tooltip this replaces: a raw "72659522" reads as noise
    /// at a glance.
    fn day_readout(&self, summary: &Arc<Summary>, day: usize, theme: &Theme) -> AnyElement {
        let date = summary.dates.get(day).cloned().unwrap_or_default();
        // flex_none is load-bearing: the card is a flex child of a slot as
        // narrow as one day, and without it flex-shrink crushes the card
        // into a vertical sliver of wrapped characters.
        let mut card = popover::popover_card(theme)
            .flex_none()
            .w(px(READOUT_WIDTH))
            .p(px(8.0))
            .flex()
            .flex_col()
            .gap(px(4.0))
            .text_size(crate::typography::ui_rems(11.5))
            .debug_selector(|| "usage-day-readout".into())
            .child(
                div()
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme.text)
                    .child(SharedString::from(short_date(&date))),
            );
        let rows = summary.day_rows(day);
        for (id, tokens) in rows.iter().filter(|(_, tokens)| *tokens > 0) {
            card = card.child(
                div()
                    .debug_selector(move || format!("usage-dayrow-{id}"))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(theme.text_muted)
                            .child(SharedString::from(id.clone())),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_color(theme.text)
                            .child(SharedString::from(compact_tokens(*tokens))),
                    ),
            );
        }
        if rows.is_empty() {
            card = card.child(
                div()
                    .text_color(theme.text_faint)
                    .child(t!("settings_providers_usage.usage.no_usage")),
            );
        } else {
            card = card.child(div().h(px(1.0)).bg(theme.ink(0.08))).child(
                div()
                    .debug_selector(|| "usage-day-total".into())
                    .flex()
                    .flex_row()
                    .justify_between()
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme.text)
                    .child(t!("settings_providers_usage.usage.total"))
                    .child(SharedString::from(compact_tokens(summary.day_total(day)))),
            );
        }
        crate::layer::glass_layer(card).into_any_element()
    }

    /// The hero block above the chart: Total tokens as the big number
    /// over the exact comma-separated count on the left, the range metric
    /// card on the right.
    fn render_total_hero(
        &self,
        reply: &UsageStatsReply,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let theme = Theme::of(cx).clone();
        let totals = &reply.totals;
        let total = totals.input + totals.output + totals.cache_read + totals.cache_write;
        let tiles = metric_tiles(reply);
        div()
            .id("usage-hero")
            .debug_selector(|| "usage-hero".into())
            .mt(px(24.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(32.0))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .text_size(crate::typography::ui_rems(12.0))
                            .text_color(theme.text_muted)
                            .child(t!("settings_providers_usage.usage.total_tokens")),
                    )
                    .child(
                        div()
                            .debug_selector(|| "usage-total".into())
                            .text_size(crate::typography::ui_rems(32.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .child(SharedString::from(compact_tokens(total))),
                    )
                    .child(
                        div()
                            .text_size(crate::typography::ui_rems(11.0))
                            .text_color(theme.text_faint)
                            .child(SharedString::from(
                                t!(
                                    "settings_providers_usage.usage.tokens_count",
                                    count = exact_tokens(total)
                                )
                                .into_owned(),
                            )),
                    ),
            )
            .child(
                div()
                    .id("usage-metrics")
                    .debug_selector(|| "usage-metrics".into())
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(theme.border)
                    .overflow_hidden()
                    .children(tiles.iter().map(|tile| self.metric_cell(tile, &theme))),
            )
    }

    /// One metric tile: the muted label over the compact value, a finer
    /// compact count on hover.
    fn metric_cell(&self, tile: &MetricTile, theme: &Theme) -> gpui::Stateful<gpui::Div> {
        // The slug is the tile's stable id — the label translates, the
        // id must not (tests and debug selectors address it).
        let slug = tile.id;
        let detail = tile.detail.clone();
        div()
            .id(SharedString::from(format!("usage-metric-{slug}")))
            .debug_selector(move || format!("usage-metric-{slug}"))
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .px(px(20.0))
            .py(px(14.0))
            .cursor_default()
            .hover(|cell| cell.bg(theme.ink(0.03)))
            .tooltip(move |_, cx| {
                cx.new(|_| crate::popover::TextTooltip(detail.clone().into()))
                    .into()
            })
            .tooltip_show_delay(DAY_TOOLTIP_DELAY)
            .child(
                div()
                    .text_size(crate::typography::ui_rems(11.0))
                    .text_color(theme.text_muted)
                    .child(tile.label.clone()),
            )
            .child(
                div()
                    .text_size(crate::typography::ui_rems(16.0))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme.text)
                    .child(SharedString::from(tile.value.clone())),
            )
    }

    /// The Activity block: the year-long token heatmap. Fixed 365-day
    /// window — the range switcher above never touches it, because the
    /// fold reads only the reply's heatmap buckets.
    fn render_heatmap(
        &self,
        reply: &UsageStatsReply,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let theme = Theme::of(cx).clone();
        let grid = fold_heatmap(reply);
        let peak = grid.cells.iter().map(|cell| cell.tokens).max().unwrap_or(0);
        let month_labels = heatmap_month_labels(&grid);
        let mut columns: Vec<Vec<Option<&HeatCell>>> =
            (0..grid.cols).map(|_| vec![None; 7]).collect();
        for cell in &grid.cells {
            columns[cell.col][cell.row] = Some(cell);
        }
        div()
            .id("usage-heatmap")
            .debug_selector(|| "usage-heatmap".into())
            .mt(px(28.0))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(widgets::section_label(
                &theme,
                t!("settings_providers_usage.usage.activity"),
            ))
            // Month labels, indented past the weekday gutter so each one
            // sits over its week column (the label may overflow the slot).
            .child(
                div()
                    .flex()
                    .flex_row()
                    // Same gap as the grid row below, or every label lands
                    // 6px left of its column.
                    .gap(px(6.0))
                    .child(div().flex_none().w(px(HEAT_GUTTER)))
                    .child(
                        div()
                            .debug_selector(|| "usage-heatmap-months".into())
                            .flex()
                            .flex_row()
                            .gap(px(HEAT_GAP))
                            .children((0..grid.cols).map(|col| {
                                let label = month_labels
                                    .iter()
                                    .find(|(label_col, _)| *label_col == col)
                                    .map(|(_, label)| label.clone());
                                div()
                                    .flex_none()
                                    .w(px(HEAT_CELL))
                                    // The label overflows its week-column
                                    // slot on ONE line — never wraps into
                                    // vertical letters; the next 1st-of-
                                    // month is weeks away, so nothing
                                    // collides.
                                    .whitespace_nowrap()
                                    .text_size(crate::typography::ui_rems(10.0))
                                    .text_color(theme.text_faint)
                                    .children(label.map(SharedString::from))
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(6.0))
                    .child(
                        // Weekday gutter: Mon/Wed/Fri at their rows.
                        div()
                            .flex_none()
                            .w(px(HEAT_GUTTER))
                            .flex()
                            .flex_col()
                            .gap(px(HEAT_GAP))
                            .children((0..7).map(|row| {
                                let label = match row {
                                    1 => Some(t!("settings_providers_usage.usage.weekday_mon")),
                                    3 => Some(t!("settings_providers_usage.usage.weekday_wed")),
                                    5 => Some(t!("settings_providers_usage.usage.weekday_fri")),
                                    _ => None,
                                };
                                div()
                                    .flex_none()
                                    .h(px(HEAT_CELL))
                                    .flex()
                                    .items_center()
                                    .text_size(crate::typography::ui_rems(10.0))
                                    .text_color(theme.text_faint)
                                    .when_some(label, |slot, label| {
                                        slot.debug_selector(move || format!("usage-heat-wd-{row}"))
                                            .child(label)
                                    })
                            })),
                    )
                    .child(
                        div()
                            .id("usage-heatmap-grid")
                            .debug_selector(|| "usage-heatmap-grid".into())
                            .flex()
                            .flex_row()
                            .gap(px(HEAT_GAP))
                            .children(columns.into_iter().map(|rows| {
                                div().flex().flex_col().gap(px(HEAT_GAP)).children(
                                    rows.into_iter().map(|cell| match cell {
                                        Some(cell) => {
                                            self.heat_cell(cell, peak, &theme).into_any_element()
                                        }
                                        None => {
                                            div().flex_none().size(px(HEAT_CELL)).into_any_element()
                                        }
                                    }),
                                )
                            })),
                    ),
            )
            .child(
                // Less→More legend: the five shades in scale order.
                div()
                    .id("usage-heatmap-legend")
                    .debug_selector(|| "usage-heatmap-legend".into())
                    .flex()
                    .flex_row()
                    .justify_end()
                    .items_center()
                    .gap(px(4.0))
                    .text_size(crate::typography::ui_rems(10.0))
                    .text_color(theme.text_faint)
                    .child(t!("settings_providers_usage.usage.less"))
                    .children((0..=4).map(|level| {
                        div()
                            .flex_none()
                            .size(px(HEAT_CELL))
                            .rounded(px(2.0))
                            .bg(heatmap_cell_color(level, &theme))
                    }))
                    .child(t!("settings_providers_usage.usage.more_scale")),
            )
    }

    /// One day cell: the 11px hover target carrying the day readout.
    fn heat_cell(&self, cell: &HeatCell, peak: u64, theme: &Theme) -> gpui::Stateful<gpui::Div> {
        let level = heatmap_level(cell.tokens, peak);
        let tooltip = SharedString::from(heatmap_tooltip(cell));
        div()
            .id(SharedString::from(format!(
                "usage-heat-{}-{}",
                cell.col, cell.row
            )))
            .debug_selector(move || format!("usage-heat-{}-{}", cell.col, cell.row))
            .flex_none()
            .size(px(HEAT_CELL))
            .rounded(px(2.0))
            .bg(heatmap_cell_color(level, theme))
            .cursor_default()
            .tooltip(move |_, cx| {
                cx.new(|_| crate::popover::TextTooltip(tooltip.clone()))
                    .into()
            })
            .tooltip_show_delay(DAY_TOOLTIP_DELAY)
    }

    /// The Breakdown block: a table over the reply's own by-model /
    /// by-project rows — the engine hands them total-descending, and the
    /// table prints one row each with its token columns and integer
    /// share.
    fn render_breakdown(
        &self,
        reply: &UsageStatsReply,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let theme = Theme::of(cx).clone();
        let entries = fold_breakdown(reply, self.breakdown_tab);
        let grand: u64 = entries.iter().map(|entry| entry.tokens).sum();
        let body = if entries.is_empty() {
            div()
                .debug_selector(|| "usage-breakdown-empty".into())
                .mt(px(10.0))
                .text_size(crate::typography::ui_rems(12.0))
                .text_color(theme.text_faint)
                .child(t!("settings_providers_usage.usage.no_usage_range"))
                .into_any_element()
        } else {
            self.breakdown_table(&entries, grand, &theme)
                .into_any_element()
        };
        div()
            .id("usage-breakdown")
            .debug_selector(|| "usage-breakdown".into())
            .mt(px(36.0))
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .child(
                        widgets::section_label(
                            &theme,
                            t!("settings_providers_usage.usage.breakdown"),
                        )
                        .flex_1()
                        .min_w_0(),
                    )
                    .child(segmented_control(
                        vec![
                            self.breakdown_chip(BreakdownTab::Models, &theme, cx),
                            self.breakdown_chip(BreakdownTab::Projects, &theme, cx),
                        ],
                        &theme,
                    )),
            )
            .child(body)
    }

    /// The table: the uppercase column header, then one row per entry.
    fn breakdown_table(&self, entries: &[BreakdownEntry], grand: u64, theme: &Theme) -> gpui::Div {
        let name_label = match self.breakdown_tab {
            BreakdownTab::Models => t!("settings_providers_usage.usage.column_model"),
            BreakdownTab::Projects => t!("settings_providers_usage.usage.column_project"),
        };
        let header = div()
            .debug_selector(|| "usage-breakdown-header".into())
            .flex()
            .flex_row()
            .items_center()
            .h(px(36.0))
            .px(px(20.0))
            .border_b_1()
            .border_color(theme.border)
            .child(self.table_header_cell(name_label, None, theme))
            .child(self.table_header_cell(
                t!("settings_providers_usage.usage.metric_input"),
                Some(TABLE_NUM_WIDTH),
                theme,
            ))
            .child(self.table_header_cell(
                t!("settings_providers_usage.usage.metric_cache_read"),
                Some(TABLE_NUM_WIDTH),
                theme,
            ))
            .child(self.table_header_cell(
                t!("settings_providers_usage.usage.metric_output"),
                Some(TABLE_NUM_WIDTH),
                theme,
            ))
            .child(self.table_header_cell(
                t!("settings_providers_usage.usage.total"),
                Some(TABLE_NUM_WIDTH),
                theme,
            ))
            .child(self.table_header_cell(
                t!("settings_providers_usage.usage.share"),
                Some(72.0),
                theme,
            ));
        let mut table = div()
            .debug_selector(|| "usage-breakdown-table".into())
            .mt(px(10.0))
            .flex()
            .flex_col()
            .rounded(px(12.0))
            .border_1()
            .border_color(theme.border)
            .child(header);
        for (index, entry) in entries.iter().enumerate() {
            let id = format!("usage-breakdown-row-{index}");
            let debug_id = id.clone();
            let row = div()
                .id(SharedString::from(id))
                .debug_selector(move || debug_id)
                .flex()
                .flex_row()
                .items_center()
                .h(px(52.0))
                .px(px(20.0))
                .when(index + 1 < entries.len(), |row| {
                    row.border_b_1().border_color(theme.border)
                })
                .child(
                    div().flex_1().min_w_0().flex().child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(crate::typography::ui_rems(12.5))
                            .text_color(theme.text)
                            .child(SharedString::from(entry.name.clone())),
                    ),
                )
                .child(self.table_num_cell(
                    compact_tokens(entry.input),
                    TABLE_NUM_WIDTH,
                    false,
                    theme,
                ))
                .child(self.table_num_cell(
                    compact_tokens(entry.cache_read),
                    TABLE_NUM_WIDTH,
                    false,
                    theme,
                ))
                .child(self.table_num_cell(
                    compact_tokens(entry.output),
                    TABLE_NUM_WIDTH,
                    false,
                    theme,
                ))
                .child(self.table_num_cell(
                    compact_tokens(entry.tokens),
                    TABLE_NUM_WIDTH,
                    true,
                    theme,
                ))
                .child(
                    div()
                        .flex_none()
                        .w(px(72.0))
                        .flex()
                        .justify_end()
                        .text_size(crate::typography::ui_rems(12.0))
                        .text_color(theme.text_muted)
                        .child(SharedString::from(format!(
                            "{}%",
                            breakdown_percent(entry.tokens, grand)
                        ))),
                );
            table = table.child(row);
        }
        table
    }

    /// One column header: uppercase, faint, right-aligned for a numeric
    /// track and left-aligned for the flexible name column.
    fn table_header_cell(
        &self,
        label: Cow<'static, str>,
        width: Option<f32>,
        theme: &Theme,
    ) -> gpui::Div {
        let mut cell = div().text_size(crate::typography::ui_rems(10.5));
        cell = match width {
            Some(width) => cell.flex_none().w(px(width)).flex().justify_end(),
            None => cell.flex_1().min_w_0().flex(),
        };
        cell.text_color(theme.text_faint)
            .font_weight(gpui::FontWeight::MEDIUM)
            .child(SharedString::from(label.to_uppercase()))
    }

    /// One numeric cell of a body row. `strong` carries the aggregate's
    /// column, the one number a row is read for.
    fn table_num_cell(&self, value: String, width: f32, strong: bool, theme: &Theme) -> gpui::Div {
        let mut cell = div()
            .flex_none()
            .w(px(width))
            .flex()
            .justify_end()
            .text_size(crate::typography::ui_rems(12.0));
        cell = if strong {
            cell.font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.text)
        } else {
            cell.text_color(theme.text_muted)
        };
        cell.child(SharedString::from(value))
    }

    /// One of the two section segments — the range switcher's shape.
    fn breakdown_chip(
        &self,
        tab: BreakdownTab,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> gpui::AnyElement {
        let (tag, label) = match tab {
            BreakdownTab::Models => ("model", t!("settings_providers_usage.usage.by_model")),
            BreakdownTab::Projects => ("project", t!("settings_providers_usage.usage.by_project")),
        };
        let active = self.breakdown_tab == tab;
        let mut chip = segment(
            SharedString::from(format!("usage-bd-tab-{tag}")),
            format!("usage-bd-tab-{tag}"),
            SharedString::from(label),
            active,
            theme,
        );
        if !active {
            chip =
                chip.on_click(cx.listener(move |page, _, _, cx| page.set_breakdown_tab(tab, cx)));
        }
        chip.into_any_element()
    }
}

/// The chart's paint pass: one hairline per Y rung, then one accent bar per
/// day — the day's total tokens. `rungs` is the shared Y scale bottom-up;
/// its last value is the ceiling every bar and gridline divides by.
fn bar_chart(summary: &Arc<Summary>, rungs: Arc<Vec<u64>>, theme: &Theme) -> AnyElement {
    let grid = theme.ink(0.08);
    let color = theme.accent;
    let totals: Vec<f32> = (0..summary.dates.len())
        .map(|day| summary.day_total(day) as f32)
        .collect();
    let days = totals.len();
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let height = f32::from(bounds.size.height);
            let width = f32::from(bounds.size.width);
            let left = f32::from(bounds.origin.x);
            let baseline = f32::from(bounds.origin.y) + height;
            let top = rungs.last().copied().unwrap_or(1).max(1) as f32;
            // The Y rungs the gutter labels — thin quads, the same
            // primitive as the bars.
            for rung in rungs.iter() {
                let y = baseline - height * (*rung as f32 / top);
                window.paint_quad(gpui::fill(
                    Bounds::new(point(px(left), px(y - 0.5)), size(px(width), px(1.0))),
                    grid,
                ));
            }
            if days == 0 {
                return;
            }
            // One slot per day; the bar takes three quarters of its slot,
            // so adjacent days read as separate columns.
            let slot = width / days as f32;
            let bar_w = slot * 0.75;
            for (day, tokens) in totals.iter().enumerate() {
                let tokens = *tokens;
                if tokens <= 0.0 {
                    continue;
                }
                let x0 = left + slot * (day as f32 + 0.5) - bar_w / 2.0;
                let bar_h = height * (tokens / top);
                // Rounded top, square base: the cap radius never exceeds
                // half the bar's height, so a one-pixel day still reads as
                // a tick instead of a blob.
                let radius = (bar_w / 2.0).min(3.0).min(bar_h / 2.0);
                window.paint_quad(gpui::quad(
                    Bounds::new(
                        point(px(x0), px(baseline - bar_h)),
                        size(px(bar_w), px(bar_h)),
                    ),
                    gpui::Corners {
                        top_left: px(radius),
                        top_right: px(radius),
                        bottom_right: px(0.0),
                        bottom_left: px(0.0),
                    },
                    color,
                    px(0.0),
                    gpui::transparent_black(),
                    gpui::BorderStyle::default(),
                ));
            }
        },
    )
    .absolute()
    .inset_0()
    .into_any_element()
}

impl Render for UsagePage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx).clone();
        let body = match &self.stats {
            Loadable::Idle | Loadable::Loading => div()
                .debug_selector(|| "usage-skeleton".into())
                .child(popover::skeleton_rows(
                    "usage-skeleton",
                    &theme,
                    3,
                    cx.entity_id(),
                    cx,
                ))
                .into_any_element(),
            Loadable::Error(error) => self.render_error(error, cx).into_any_element(),
            Loadable::Ready(reply) => {
                if reply.chat_count == 0 {
                    self.render_empty(cx).into_any_element()
                } else {
                    div()
                        .flex()
                        .flex_col()
                        // Stale-while-revalidate: a reload dims the page in
                        // place — the header spinner carries the activity —
                        // instead of blanking to skeletons.
                        .when(self.reloading, |page| page.opacity(0.6))
                        .child(self.render_header(reply, cx))
                        .child(self.render_total_hero(reply, cx))
                        .child(self.render_summary(reply, cx))
                        .child(self.render_heatmap(reply, cx))
                        .child(self.render_breakdown(reply, cx))
                        .into_any_element()
                }
            }
        };
        div()
            .id("usage-page")
            .size_full()
            .overflow_y_scroll()
            .child(widgets::page_column().child(title_row(&theme)).child(body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use holt_rpc::{RpcError, RpcReply, RpcService};
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    /// What the fake engine answers the next `UsageStats` call with.
    #[derive(Clone)]
    enum Scripted {
        Ok(serde_json::Value),
        Failed(String),
        UnknownMethod,
    }

    /// A scripted `UsageStats` engine: pops the answer queue, falling back
    /// to `steady_state` once it runs dry, and records every `days` it was
    /// asked for.
    struct FakeEngine {
        answers: Mutex<VecDeque<Scripted>>,
        steady_state: Mutex<Scripted>,
        calls: Mutex<Vec<u32>>,
    }

    #[async_trait]
    impl RpcService for FakeEngine {
        async fn handle(
            &self,
            method: &str,
            params: serde_json::Value,
        ) -> Result<RpcReply, RpcError> {
            if method != methods::USAGE_STATS {
                return Err(RpcError::UnknownMethod(method.to_string()));
            }
            let days = params
                .get("days")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0) as u32;
            self.calls.lock().unwrap().push(days);
            let answer = self
                .answers
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| self.steady_state.lock().unwrap().clone());
            match answer {
                Scripted::Ok(value) => RpcReply::value(&value),
                Scripted::Failed(message) => Err(RpcError::Failed(message)),
                Scripted::UnknownMethod => Err(RpcError::UnknownMethod(method.to_string())),
            }
        }
    }

    /// A ready reply the tolerant frame decodes — the aggregate's whole
    /// shape is ticket 01's contract, the page only reads the count.
    fn reply(chat_count: u64) -> Scripted {
        Scripted::Ok(serde_json::json!({
            "chatCount": chat_count,
            "days": 30,
            "totals": {
                "input": 100, "output": 10, "cacheRead": 3, "cacheWrite": 4,
                "cacheHit": 0.029, "activeDays": 2,
            },
            "models": [], "byModel": [], "byProject": [], "heatmap": [],
        }))
    }

    struct Harness<'a> {
        page: Entity<UsagePage>,
        visual: &'a mut gpui::VisualTestContext,
        engine: Arc<FakeEngine>,
        runtime: tokio::runtime::Runtime,
        _dir: tempfile::TempDir,
    }

    impl Harness<'_> {
        /// Drive RPC dispatch a few rounds (test thread), then the gpui
        /// foreground executor.
        fn pump(&mut self) {
            for _ in 0..6 {
                self.runtime
                    .block_on(async { tokio::task::yield_now().await });
                self.visual.run_until_parked();
            }
            // A window only repaints on notify, and debug_bounds reads the
            // last DRAWN frame — poke the page so the settled state is what
            // the bounds assertions see.
            self.page.update(&mut *self.visual, |_, cx| cx.notify());
            self.visual.run_until_parked();
        }

        fn present(&mut self, selector: &'static str) -> bool {
            self.visual.debug_bounds(selector).is_some()
        }

        /// Repaint without draining the RPC: `run_until_parked` alone never
        /// resolves the tokio-side call, so the page stays wherever the last
        /// state change put it.
        fn repaint(&mut self) {
            self.page.update(&mut *self.visual, |_, cx| cx.notify());
            self.visual.run_until_parked();
        }

        fn click(&mut self, selector: &'static str) {
            let bounds = self
                .visual
                .debug_bounds(selector)
                .unwrap_or_else(|| panic!("{selector} renders"));
            self.visual
                .simulate_click(bounds.center(), Default::default());
        }

        fn days(&self) -> u32 {
            self.visual.read(|cx| self.page.read(cx).days)
        }

        fn loading(&self) -> bool {
            self.visual.read(|cx| self.page.read(cx).stats.is_loading())
        }

        fn reloading(&self) -> bool {
            self.visual.read(|cx| self.page.read(cx).reloading)
        }

        fn loaded_days(&self) -> u32 {
            self.visual.read(|cx| self.page.read(cx).loaded_days)
        }

        fn error(&self) -> Option<String> {
            self.visual
                .read(|cx| self.page.read(cx).stats.error().map(str::to_string))
        }

        fn calls(&self) -> Vec<u32> {
            self.engine.calls.lock().unwrap().clone()
        }

        /// An element's measured bounds — the geometry-assertion lookup.
        fn bounds(&mut self, selector: &'static str) -> gpui::Bounds<gpui::Pixels> {
            self.visual
                .debug_bounds(selector)
                .unwrap_or_else(|| panic!("{selector} renders"))
        }
    }

    fn harness<'a>(
        cx: &'a mut gpui::TestAppContext,
        answers: Vec<Scripted>,
        steady_state: Scripted,
    ) -> Harness<'a> {
        let engine = Arc::new(FakeEngine {
            answers: Mutex::new(answers.into()),
            steady_state: Mutex::new(steady_state),
            calls: Mutex::new(Vec::new()),
        });
        // `memory_client` spawns its dispatch loop with `tokio::spawn`,
        // which needs a runtime context on this thread.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        cx.update(|cx| {
            cx.set_global(Theme::default());
            crate::settings::init(crate::settings::UiSettings::default(), dir.path(), cx);
        });
        let app_state = cx.new(|_| AppState::new());
        let client = {
            let _guard = runtime.enter();
            holt_rpc::memory_client(engine.clone())
        };
        app_state.update(cx, |state, cx| state.attach_test_engine(client, cx));
        let (page, visual) =
            cx.add_window_view(|_window, cx| UsagePage::new(app_state.clone(), cx));
        let mut harness = Harness {
            page,
            visual,
            engine,
            runtime,
            _dir: dir,
        };
        harness.pump();
        harness
    }

    /// The group catalog's runtime spot check: sentinel values resolve
    /// through rust-i18n itself in both locales, placeholders substituted.
    /// (The global `catalog_resolves_through_rust_i18n` walk stops at
    /// another group's in-flight key, so this group's runtime resolution
    /// is verified here.) The follow-up walk then covers EVERY leaf of
    /// this group's two files against `t!`, so a key the real YAML
    /// parser dropped cannot hide.
    #[test]
    fn group_catalog_resolves_through_rust_i18n_in_both_locales() {
        let _guard = crate::i18n::tests::locale_lock();
        assert_eq!(
            t!(
                "settings_providers_usage.usage.page_title",
                locale = "zh-CN"
            )
            .as_ref(),
            "用量"
        );
        assert_eq!(
            t!(
                "settings_providers_usage.usage.tokens_count",
                locale = "zh-CN",
                count = "1.5k"
            )
            .as_ref(),
            "1.5k 个 token"
        );
        assert_eq!(
            t!(
                "settings_providers_usage.providers.probe.ok_latency",
                locale = "en-US",
                count = 3,
                ms = 120
            )
            .as_ref(),
            "Endpoint reachable · 3 models · 120 ms"
        );
        assert_eq!(
            t!(
                "settings_providers_usage.mcp.tools_count",
                locale = "zh-CN",
                count = 4
            )
            .as_ref(),
            "✓ 4 个工具"
        );

        // Walk every leaf of this group's two files (the same 2-space
        // subset the crate parser accepts) and require rust-i18n to hand
        // back exactly that value in the file's own locale.
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("locales");
        for (locale_dir, tag) in [("en-US", "en-US"), ("zh-CN", "zh-CN")] {
            let text =
                std::fs::read_to_string(root.join(locale_dir).join("settings-providers-usage.yml"))
                    .unwrap();
            assert_eq!(text.lines().next(), Some("_version: 2"));
            let mut stack: Vec<String> = Vec::new();
            for line in text.lines().skip(1) {
                let trimmed = line.trim_end();
                if trimmed.trim().is_empty() || trimmed.trim_start().starts_with('#') {
                    continue;
                }
                let indent = trimmed.len() - trimmed.trim_start().len();
                while stack.len() > indent / 2 {
                    stack.pop();
                }
                let key = trimmed.trim_start();
                let Some((key, value)) = key.split_once(": ") else {
                    stack.push(key.trim_end_matches(':').to_string());
                    continue;
                };
                if value.is_empty() {
                    continue;
                }
                let value = value
                    .strip_prefix('"')
                    .and_then(|v| v.strip_suffix('"'))
                    .unwrap_or(value);
                let dotted = stack.join(".");
                assert_eq!(key, tag, "{dotted} must be tagged {tag}");
                assert_eq!(
                    t!(dotted.as_str(), locale = tag).as_ref(),
                    value,
                    "rust-i18n and the yml disagree on {dotted} ({tag})"
                );
            }
        }
        crate::i18n::tests::reset_locale();
    }

    /// The English page copy is pinned here against accidental drift —
    /// the catalog lookup and the literal must agree. Hold the locale
    /// lock and pin the locale so a concurrent switching test can't flip
    /// what `t!` resolves to.
    #[test]
    fn the_copy_matches_the_spec_verbatim() {
        let _guard = crate::i18n::tests::locale_lock();
        crate::i18n::tests::reset_locale();
        assert_eq!(header_count_text(3, 30), "3 chats · last 30 days");
        assert_eq!(header_count_text(12, 7), "12 chats · last 7 days");
        assert_eq!(header_count_text(1, 90), "1 chats · last 90 days");
        assert_eq!(
            t!("settings_providers_usage.usage.page_title").as_ref(),
            "Usage"
        );
        assert_eq!(
            t!("settings_providers_usage.usage.error_title").as_ref(),
            "Couldn't load model usage"
        );
        assert_eq!(
            t!("settings_providers_usage.usage.empty_title").as_ref(),
            "No model usage yet"
        );
        assert_eq!(
            t!("settings_providers_usage.usage.empty_detail").as_ref(),
            "Token usage is collected from the chats you run in holt. Run \
             a few chats and usage will appear here."
        );
        assert_eq!(
            t!("settings_providers_usage.usage.refresh_tooltip").as_ref(),
            "Refresh usage stats"
        );
        // Version skew names the skew, never a "restart the app" instruction.
        assert_eq!(
            t!("settings_providers_usage.usage.version_skew").as_ref(),
            "Usage stats aren't available — the engine doesn't support them yet"
        );
        assert!(
            !t!("settings_providers_usage.usage.version_skew")
                .to_lowercase()
                .contains("restart")
        );
    }

    #[gpui::test]
    fn the_ready_reply_renders_the_header_bar(cx: &mut gpui::TestAppContext) {
        let mut harness = harness(cx, vec![], reply(3));

        assert_eq!(harness.days(), 30, "the page opens on the 30d range");
        assert!(!harness.loading());
        assert_eq!(harness.error(), None);
        assert!(harness.present("usage-header"), "the normal state renders");
        assert!(harness.present("usage-range-7"));
        assert!(harness.present("usage-range-30"));
        assert!(harness.present("usage-range-90"));
        assert!(harness.present("usage-refresh"));
        assert!(
            !harness.present("usage-empty"),
            "a reply with chats never shows the empty state"
        );
        assert_eq!(harness.calls(), vec![30], "one call on entry");
    }

    #[gpui::test]
    fn an_engine_without_the_method_lands_in_version_skew_copy(cx: &mut gpui::TestAppContext) {
        let _guard = crate::i18n::tests::locale_lock();
        crate::i18n::tests::reset_locale();
        let mut harness = harness(cx, vec![], Scripted::UnknownMethod);

        assert_eq!(
            harness.error().as_deref(),
            Some(
                t!("settings_providers_usage.usage.version_skew")
                    .into_owned()
                    .as_str()
            ),
            "UnknownMethod reads as version skew, not the raw error"
        );
        assert!(
            harness.present("usage-retry"),
            "the error state offers Retry"
        );
        assert!(!harness.present("usage-header"));
    }

    #[gpui::test]
    fn a_failure_shows_the_headline_and_retry_recovers(cx: &mut gpui::TestAppContext) {
        let mut harness = harness(
            cx,
            vec![Scripted::Failed("the engine fell over".into())],
            reply(2),
        );

        // First load failed: the headline strip, the specific reason, Retry.
        assert_eq!(
            harness.error().as_deref(),
            Some("the engine fell over"),
            "the error carries the specific reason"
        );
        assert!(harness.present("usage-retry"));

        // Retry is a full reload of the current range.
        harness.click("usage-retry");
        assert!(harness.loading(), "retry re-enters the loading state");
        harness.pump();
        assert_eq!(harness.error(), None);
        assert!(harness.present("usage-header"));
        assert_eq!(harness.calls(), vec![30, 30], "retry re-sent the RPC");
    }

    #[gpui::test]
    fn a_fresh_install_shows_the_empty_copy(cx: &mut gpui::TestAppContext) {
        let mut harness = harness(cx, vec![], reply(0));

        assert!(harness.present("usage-empty"));
        assert!(!harness.present("usage-header"), "no header without usage");
        assert_eq!(harness.error(), None, "empty is not an error");
    }

    #[gpui::test]
    fn switching_range_and_refreshing_rerun_the_rpc_stale_visible(cx: &mut gpui::TestAppContext) {
        let mut harness = harness(cx, vec![], reply(5));
        assert_eq!(harness.calls(), vec![30]);

        // The range switch re-queries with the new days — but the stale
        // page stays on screen (dimmed, spinner in the header) until the
        // fresh reply lands; a switch never blanks the page to skeletons.
        harness.click("usage-range-7");
        assert!(!harness.loading(), "ready data never drops to skeletons");
        assert!(harness.reloading());
        assert_eq!(harness.days(), 7);
        assert_eq!(
            harness.loaded_days(),
            30,
            "the count line still names the window on screen"
        );
        harness.repaint();
        assert!(
            harness.present("usage-header"),
            "stale content stays visible"
        );
        assert!(harness.present("usage-refresh-spinner"));
        harness.pump();
        assert!(!harness.reloading());
        assert_eq!(harness.loaded_days(), 7);
        assert!(
            !harness.present("usage-refresh-spinner"),
            "the spinner retires with the reload"
        );
        assert_eq!(harness.calls(), vec![30, 7]);

        // Refresh re-runs the current range through the same veil.
        harness.click("usage-refresh");
        assert!(harness.reloading());
        harness.pump();
        assert!(!harness.reloading());
        assert_eq!(harness.days(), 7);
        assert_eq!(harness.calls(), vec![30, 7, 7]);

        // Back to 90d.
        harness.click("usage-range-90");
        harness.pump();
        assert_eq!(harness.days(), 90);
        assert_eq!(harness.calls(), vec![30, 7, 7, 90]);
    }

    // -------------------------------------------------------------------
    // Ticket 03 — the summary area: Total, metric card, chart
    // -------------------------------------------------------------------

    /// A two-model reply over a three-day axis. Openai carries 300 tokens
    /// (75%: 200/50/50), anthropic 100 (25%: 0/60/40); day totals are
    /// 200/110/90 with a 200 peak.
    fn summary_reply_json() -> serde_json::Value {
        serde_json::json!({
            "chatCount": 2,
            "days": 30,
            "totals": {
                "input": 500, "output": 50, "cacheRead": 40, "cacheWrite": 10,
                "cacheHit": 0.074, "activeDays": 3,
            },
            "models": [
                {"provider": "openai", "model": "gpt-5.4", "days": [
                    {"date": "2026-09-14", "tokens": 200},
                    {"date": "2026-09-15", "tokens": 50},
                    {"date": "2026-09-16", "tokens": 50},
                ]},
                {"provider": "anthropic", "model": "claude-opus", "days": [
                    {"date": "2026-09-14", "tokens": 0},
                    {"date": "2026-09-15", "tokens": 60},
                    {"date": "2026-09-16", "tokens": 40},
                ]},
            ],
            "byModel": [], "byProject": [], "heatmap": [],
        })
    }

    fn summary_reply() -> Scripted {
        Scripted::Ok(summary_reply_json())
    }

    fn decode_reply(value: serde_json::Value) -> UsageStatsReply {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn the_fold_aligns_series_on_the_shared_day_axis() {
        let summary = fold_summary(&decode_reply(summary_reply_json()));
        assert_eq!(summary.series.len(), 2);
        assert_eq!(summary.dates, ["2026-09-14", "2026-09-15", "2026-09-16"]);
        // Series keep the reply's order (total descending) and sum their
        // own days into the range total.
        assert_eq!(summary.series[0].id, "openai/gpt-5.4");
        assert_eq!(summary.series[0].tokens, 300);
        assert_eq!(summary.series[0].per_day, vec![200, 50, 50]);
        assert_eq!(summary.series[1].id, "anthropic/claude-opus");
        assert_eq!(summary.series[1].tokens, 100);
        assert_eq!(summary.grand_total, 400);

        // A series shorter than the axis is padded with zeroes, so it can
        // never skew a day total or the alignment.
        let mut short = decode_reply(summary_reply_json());
        short.models[1].days.pop();
        let summary = fold_summary(&short);
        assert_eq!(summary.series[1].per_day, vec![0, 60, 0]);
        assert_eq!(summary.series[1].tokens, 60);
    }

    #[test]
    fn the_day_totals_and_scale_follow_the_series() {
        let summary = fold_summary(&decode_reply(summary_reply_json()));

        // Both series' rows, the day Total as their sum, and the Y scale
        // topping out at the tallest day.
        assert_eq!(summary.day_rows(1).len(), 2);
        assert_eq!(summary.day_total(1), 110);
        assert_eq!(summary.day_total(0), 200);
        assert_eq!(summary.peak_day(), 200);

        let rows = summary.day_rows(1);
        assert_eq!(rows[0].0, "openai/gpt-5.4");
        assert_eq!(rows[0].1, 50);
        assert_eq!(rows[1].0, "anthropic/claude-opus");
        assert_eq!(rows[1].1, 60);

        // A day outside the axis reads as zero rather than panicking.
        assert_eq!(summary.day_total(9), 0);
    }

    #[test]
    fn the_hero_caption_prints_the_exact_count() {
        assert_eq!(exact_tokens(0), "0");
        assert_eq!(exact_tokens(999), "999");
        assert_eq!(exact_tokens(1_000), "1,000");
        assert_eq!(exact_tokens(858_392_112), "858,392,112");
    }

    #[gpui::test]
    fn the_hero_carries_the_metric_card_beside_the_total(cx: &mut gpui::TestAppContext) {
        let mut harness = harness(cx, vec![], summary_reply());

        // The hero block rides above the Daily usage chart, and the metric
        // card rides inside the hero, right of the Total block — not as a
        // strip below the chart.
        assert!(harness.present("usage-hero"));
        assert!(harness.present("usage-total"), "the hero total renders");
        assert!(harness.present("usage-metrics"));
        let hero = harness.bounds("usage-hero");
        let chart = harness.bounds("usage-summary");
        assert!(
            hero.bottom() <= chart.origin.y,
            "the hero rides above the chart: {hero:?} vs {chart:?}"
        );
        let total = harness.bounds("usage-total");
        let metrics = harness.bounds("usage-metrics");
        assert!(
            metrics.left() >= total.right(),
            "the metric card sits right of the total: {metrics:?} vs {total:?}"
        );
        assert!(
            metrics.origin.y >= hero.origin.y
                && metrics.origin.y <= hero.origin.y + px(8.0)
                && metrics.bottom() <= hero.bottom(),
            "the metric card stays inside the hero row: {metrics:?} vs {hero:?}"
        );
        for slug in [
            "input",
            "output",
            "cache-read",
            "cache-write",
            "cache-hit",
            "active-days",
        ] {
            assert!(
                harness.present(Box::leak(format!("usage-metric-{slug}").into_boxed_str())),
                "the {slug} tile renders"
            );
        }
    }

    #[test]
    fn metric_tiles_print_compact_and_hover_finer() {
        // The assertions pin the English copy: hold the locale lock and
        // pin the locale so a concurrent switching test can't flip it.
        let _guard = crate::i18n::tests::locale_lock();
        crate::i18n::tests::reset_locale();
        let tiles = metric_tiles(&decode_reply(summary_reply_json()));
        let by_id = |name: &str| {
            tiles
                .iter()
                .find(|tile| tile.id == name)
                .unwrap_or_else(|| panic!("no {name} tile"))
        };
        assert_eq!(tiles.len(), 6);
        assert_eq!(by_id("input").value, "500");
        assert_eq!(by_id("input").detail, "500 tokens");
        assert_eq!(by_id("cache-read").value, "40");
        assert_eq!(by_id("cache-write").value, "10");
        // The hit tile prints the engine's own rate as a percentage — the
        // one with cache writes out of the denominator — and echoes the
        // fraction on hover, compact like everything else.
        assert_eq!(by_id("cache-hit").value, "7.4%");
        assert_eq!(
            by_id("cache-hit").detail,
            "40 of 540 prompt tokens served from cache"
        );
        assert_eq!(by_id("active-days").value, "3");
        assert_eq!(
            by_id("active-days").detail,
            "3 of 30 days in range had usage"
        );

        // Billion-scale counts stay compact on hover too — one decimal
        // finer than the tile, never raw digits, so the tooltip's width
        // is bounded no matter how the range grows.
        let mut huge = decode_reply(summary_reply_json());
        huge.totals.input = 47_707_741;
        huge.totals.cache_read = 1_519_624_030;
        let tiles = metric_tiles(&huge);
        let by_id = |name: &str| {
            tiles
                .iter()
                .find(|tile| tile.id == name)
                .unwrap_or_else(|| panic!("no {name} tile"))
        };
        assert_eq!(by_id("input").value, "47.7M");
        assert_eq!(by_id("input").detail, "47.71M tokens");
        assert_eq!(by_id("cache-read").value, "1.5B");
        assert_eq!(
            by_id("cache-hit").detail,
            "1.52B of 1.57B prompt tokens served from cache"
        );

        // A range with no prompt tokens has no rate to print.
        let mut cold = decode_reply(summary_reply_json());
        cold.totals.cache_hit = None;
        cold.totals.input = 0;
        cold.totals.cache_read = 0;
        assert_eq!(
            metric_tiles(&cold)
                .iter()
                .find(|t| t.id == "cache-hit")
                .unwrap()
                .value,
            "—"
        );

        // OpenAI-compatible providers never report a cache write, so the
        // tile only exists when some usage in range reported one.
        let mut no_write = decode_reply(summary_reply_json());
        no_write.totals.cache_write = 0;
        assert_eq!(metric_tiles(&no_write).len(), 5);
        assert!(
            !metric_tiles(&no_write)
                .iter()
                .any(|t| t.id == "cache-write")
        );
    }

    #[gpui::test]
    fn the_summary_paints_the_day_columns(cx: &mut gpui::TestAppContext) {
        let mut harness = harness(cx, vec![], summary_reply());
        assert!(harness.present("usage-summary"));
        assert!(harness.present("usage-total"));

        // The chart body paints at its fixed height, one hover column per
        // day of the axis — three here, each the full chart height (the
        // chart root adds the X-label row below).
        let column = harness.bounds("usage-day-1");
        assert_eq!(column.size.height, px(CHART_HEIGHT));
        assert!(harness.present("usage-day-0"));
        assert!(harness.present("usage-day-2"));
        assert!(!harness.present("usage-day-3"));

        // The chart is one accent series per day: no model legend line.
        assert!(!harness.present("usage-legend"));
    }

    #[gpui::test]
    fn an_empty_range_shows_a_quiet_placeholder(cx: &mut gpui::TestAppContext) {
        // Chats exist, but the range's model series is empty (usage lives
        // outside the window, or none at all): the chart collapses to one
        // quiet line instead of an empty grid with a "0 / 1" axis.
        let mut harness = harness(cx, vec![], reply(3));

        assert!(harness.present("usage-header"), "the page still renders");
        assert!(harness.present("usage-chart-empty"));
        assert!(
            !harness.present("usage-day-0"),
            "no hover columns without data"
        );
    }

    #[gpui::test]
    fn the_readout_keeps_its_width_over_a_narrow_slot(cx: &mut gpui::TestAppContext) {
        // Thirty days of one model: each day slot shrinks far below the
        // readout's fixed width — the card must ride its flex_none and
        // overflow the slot, not crush into a vertical sliver.
        let today = chrono::Local::now().date_naive();
        let days: Vec<serde_json::Value> = (0..30)
            .map(|i| {
                day_json(
                    &(today - chrono::Duration::days(29 - i as i64))
                        .format("%Y-%m-%d")
                        .to_string(),
                    (i + 1) as u64,
                )
            })
            .collect();
        let reply = Scripted::Ok(serde_json::json!({
            "chatCount": 1, "days": 30,
            "totals": { "input": 10, "output": 10, "cacheRead": 0,
                        "cacheWrite": 0, "cacheHit": null, "activeDays": 30 },
            "models": [{"provider": "p", "model": "m", "days": days}],
            "byModel": [], "byProject": [], "heatmap": [],
        }));
        let mut harness = harness(cx, vec![], reply);

        let column = harness.bounds("usage-day-15");
        assert!(
            column.size.width < px(READOUT_WIDTH),
            "the fixture must produce slots narrower than the readout"
        );
        harness
            .visual
            .simulate_mouse_move(column.center(), None, Default::default());
        harness.repaint();

        let readout = harness.bounds("usage-day-readout");
        assert!(
            (f32::from(readout.size.width) - READOUT_WIDTH).abs() < 1.0,
            "the readout keeps its fixed width, got {:?}",
            readout.size.width
        );
    }

    #[gpui::test]
    fn a_hovered_day_pins_its_readout_inside_the_plot(cx: &mut gpui::TestAppContext) {
        let mut harness = harness(cx, vec![], summary_reply());
        assert!(
            !harness.present("usage-day-readout"),
            "no readout until a column is hovered"
        );

        // Hover the middle day: the readout pins inside the chart body —
        // never over the Y gutter or outside the plot.
        let column = harness.bounds("usage-day-1");
        harness
            .visual
            .simulate_mouse_move(column.center(), None, Default::default());
        harness.repaint();
        assert!(harness.present("usage-day-readout"));
        assert!(harness.present("usage-dayrow-anthropic/claude-opus"));
        let readout = harness.bounds("usage-day-readout");
        let plot = harness.bounds("usage-day-0");
        let plot_right = harness.bounds("usage-day-2").right();
        assert!(
            readout.left() >= plot.left() && readout.right() <= plot_right,
            "the readout stays between the plot's edges: {readout:?}"
        );

        // Moving off the chart clears it.
        let header = harness.bounds("usage-refresh");
        harness
            .visual
            .simulate_mouse_move(header.center(), None, Default::default());
        harness.repaint();
        assert!(
            !harness.present("usage-day-readout"),
            "the readout follows the pointer off the columns"
        );
    }

    // -------------------------------------------------------------------
    // Ticket 04 — the Activity heatmap
    // -------------------------------------------------------------------

    fn day_json(date: &str, tokens: u64) -> serde_json::Value {
        serde_json::json!({ "date": date, "tokens": tokens })
    }

    /// A real 365-day heatmap ending `today` — the engine's fixed
    /// window — with three peaks (500, 1000, 200) so the scale has shape.
    fn heatmap_reply_ending(today: chrono::NaiveDate) -> Scripted {
        let tokens = |i: usize| match i {
            100 => 500,
            200 => 1000,
            364 => 200,
            _ => 0,
        };
        let heatmap: Vec<serde_json::Value> = (0..365)
            .map(|i| {
                day_json(
                    &(today - chrono::Duration::days(364 - i as i64))
                        .format("%Y-%m-%d")
                        .to_string(),
                    tokens(i),
                )
            })
            .collect();
        Scripted::Ok(serde_json::json!({
            "chatCount": 1,
            "days": 30,
            "totals": {
                "input": 1, "output": 1, "cacheRead": 0, "cacheWrite": 0,
                "cacheHit": null, "activeDays": 3,
            },
            "models": [], "byModel": [], "byProject": [],
            "heatmap": heatmap,
        }))
    }

    /// A two-week window ending Wednesday 2026-09-16: it starts Thursday
    /// 2026-09-03, so the Sunday-first grid needs a 4-cell leading offset.
    fn two_week_reply() -> serde_json::Value {
        let end = chrono::NaiveDate::from_ymd_opt(2026, 9, 16).unwrap();
        let heatmap: Vec<serde_json::Value> = (0..14)
            .map(|i| {
                day_json(
                    &(end - chrono::Duration::days(13 - i as i64))
                        .format("%Y-%m-%d")
                        .to_string(),
                    (i * 10) as u64,
                )
            })
            .collect();
        serde_json::json!({
            "chatCount": 1, "days": 30,
            "totals": { "input": 0, "output": 0, "cacheRead": 0,
                        "cacheWrite": 0, "cacheHit": null, "activeDays": 14 },
            "models": [], "byModel": [], "byProject": [],
            "heatmap": heatmap,
        })
    }

    fn cell(grid: &HeatmapGrid, col: usize, row: usize) -> &HeatCell {
        grid.cells
            .iter()
            .find(|cell| cell.col == col && cell.row == row)
            .unwrap_or_else(|| panic!("no cell at {col},{row}"))
    }

    #[test]
    fn the_heatmap_wraps_onto_sunday_first_weeks() {
        let grid = fold_heatmap(&decode_reply(two_week_reply()));

        // Thursday start: 4 leading offsets, 14 days, three week columns.
        assert_eq!(grid.cols, 3);
        let first = cell(&grid, 0, 4);
        assert_eq!(first.date.to_string(), "2026-09-03");
        // The days flow down each column: Friday 09-04 lands under it.
        assert_eq!(cell(&grid, 0, 5).date.to_string(), "2026-09-04");
        // The last day (Wednesday) sits at column 2, row 3 — aligned to
        // its own weekday, not packed to the top.
        let last = cell(&grid, 2, 3);
        assert_eq!(last.date.to_string(), "2026-09-16");
    }

    #[test]
    fn heatmap_levels_quarter_the_peak_and_empty_days_stay_lowest() {
        let peak = 100;
        assert_eq!(heatmap_level(0, peak), 0);
        assert_eq!(heatmap_level(1, peak), 1, "any token beats the empty shade");
        assert_eq!(heatmap_level(25, peak), 1);
        assert_eq!(heatmap_level(26, peak), 2);
        assert_eq!(heatmap_level(75, peak), 3);
        assert_eq!(
            heatmap_level(100, peak),
            4,
            "the peak reaches the top level"
        );
        // A year with no usage at all has no scale to climb.
        assert_eq!(heatmap_level(10, 0), 0);
    }

    #[test]
    fn the_scale_rounds_the_peak_to_clean_rungs() {
        // The reference chart's shape: rungs land on round numbers and the
        // top rung clears the peak.
        assert_eq!(
            scale_rungs(188_000_000),
            vec![0, 50_000_000, 100_000_000, 150_000_000, 200_000_000]
        );
        assert_eq!(
            scale_rungs(30_000_000),
            vec![0, 10_000_000, 20_000_000, 30_000_000]
        );
        assert_eq!(scale_rungs(110), vec![0, 50, 100, 150]);
        // Small counts stay whole-token rungs.
        assert_eq!(scale_rungs(9), vec![0, 5, 10]);
        assert_eq!(scale_rungs(1), vec![0, 1]);
    }

    #[test]
    fn x_labels_label_every_bar_until_dense() {
        assert_eq!(label_stride(7), 1);
        assert_eq!(label_stride(14), 1);
        assert_eq!(label_stride(30), 3);
        assert_eq!(label_stride(90), 8);
    }

    #[test]
    fn axis_dates_print_short() {
        assert_eq!(short_date("2026-09-16"), "Sep 16");
        assert_eq!(short_date("2026-08-01"), "Aug 1");
        assert_eq!(short_date("not a date"), "not a date");
    }

    #[test]
    fn the_heatmap_hover_prints_compact_and_short() {
        // Pinning the English hover copy under the lock.
        let _guard = crate::i18n::tests::locale_lock();
        crate::i18n::tests::reset_locale();
        let grid = fold_heatmap(&decode_reply(two_week_reply()));
        let wednesday = cell(&grid, 2, 3);
        assert_eq!(heatmap_tooltip(wednesday), "130 tokens on Sep 16, 2026");
        // Big counts stay glanceable, never a digit soup.
        let big = HeatCell {
            date: wednesday.date,
            tokens: 114_891,
            col: 0,
            row: 0,
        };
        assert_eq!(heatmap_tooltip(&big), "114.9k tokens on Sep 16, 2026");
    }

    #[test]
    fn month_labels_mark_where_a_month_first_appears() {
        // A 33-day window spanning one month boundary: Aug 15 (Sat) 2026
        // to Sep 16. The column-month-change rule labels the leading
        // partial month at column 0, then Sep where its days first appear
        // (Sep 1 lands in column 3: 6 leading offsets + 17 days).
        let end = chrono::NaiveDate::from_ymd_opt(2026, 9, 16).unwrap();
        let heatmap: Vec<serde_json::Value> = (0..33)
            .map(|i| {
                day_json(
                    &(end - chrono::Duration::days(32 - i as i64))
                        .format("%Y-%m-%d")
                        .to_string(),
                    0,
                )
            })
            .collect();
        let reply = serde_json::json!({
            "chatCount": 1, "days": 30,
            "totals": { "input": 0, "output": 0, "cacheRead": 0,
                        "cacheWrite": 0, "cacheHit": null, "activeDays": 0 },
            "models": [], "byModel": [], "byProject": [],
            "heatmap": heatmap,
        });
        let grid = fold_heatmap(&decode_reply(reply));
        let labels = heatmap_month_labels(&grid);
        assert_eq!(
            labels,
            vec![(0, "Aug".to_string()), (3, "Sep".to_string())],
            "{labels:?}"
        );
    }

    #[gpui::test]
    fn the_heatmap_grid_aligns_to_today_and_stays_hittable(cx: &mut gpui::TestAppContext) {
        // The clock is read once: fixture and assertions share one today,
        // so a midnight rollover mid-test cannot desync them.
        let today = chrono::Local::now().date_naive();
        let mut harness = harness(cx, vec![], heatmap_reply_ending(today));

        assert!(harness.present("usage-heatmap"));
        assert!(harness.present("usage-heatmap-grid"));
        assert!(harness.present("usage-heatmap-legend"));

        // Today is the last bucket: its column is the 53rd (index 52) and
        // its row is today's own weekday, Sunday-first.
        let today = chrono::Local::now().date_naive();
        let offset = today.weekday().num_days_from_sunday() as usize;
        let spot = offset + 364;
        let (col, row) = (spot / 7, spot % 7);
        let today_cell = harness.bounds(Box::leak(
            format!("usage-heat-{col}-{row}").into_boxed_str(),
        ));
        assert_eq!(
            (today_cell.size.width, today_cell.size.height),
            (px(HEAT_CELL), px(HEAT_CELL)),
            "the small hover target is laid out at cell size"
        );

        // The grid hugs today: the cell after today in its own column
        // does not exist, and the leading column starts at today's
        // weekday offset.
        if row < 6 {
            let next = Box::leak(format!("usage-heat-{col}-{}", row + 1).into_boxed_str());
            assert!(!harness.present(next), "no cell exists past today");
        }
        assert_eq!(
            harness.present("usage-heat-0-0"),
            offset == 0,
            "the leading column starts at today's weekday offset"
        );

        // Weekday gutter: exactly Mon/Wed/Fri carry labels.
        assert!(harness.present("usage-heat-wd-1"));
        assert!(harness.present("usage-heat-wd-3"));
        assert!(harness.present("usage-heat-wd-5"));
        assert!(!harness.present("usage-heat-wd-0"));

        // The heatmap is range-independent: the reply's buckets are the
        // same fixed year whatever the switcher does.
        harness.click("usage-range-7");
        harness.pump();
        assert!(
            harness.present(Box::leak(
                format!("usage-heat-{col}-{row}").into_boxed_str()
            )),
            "the heatmap survives a range switch unchanged"
        );
    }

    // -------------------------------------------------------------------
    // Ticket 05 — the Breakdown table
    // -------------------------------------------------------------------

    /// Three model rows, three project groups (same-basename directories,
    /// plus the Deleted chats catch-all), one path long enough to test
    /// truncation, and one zero-total model that must never render.
    fn breakdown_reply_json() -> serde_json::Value {
        let long_path = format!("/very/deep/{}", "nested/".repeat(24));
        serde_json::json!({
            "chatCount": 3,
            "days": 30,
            "totals": {
                "input": 480, "output": 140, "cacheRead": 90, "cacheWrite": 0,
                "cacheHit": 0.158, "activeDays": 5,
            },
            "models": [], "heatmap": [],
            "byModel": [
                {"provider": "openai", "model": "gpt-5.4",
                 "input": 200, "output": 60, "cacheRead": 40, "total": 300},
                {"provider": "anthropic", "model": "claude-opus",
                 "input": 70, "output": 20, "cacheRead": 10, "total": 100},
                {"provider": "openai", "model": "gpt-5-mini",
                 "input": 30, "output": 15, "cacheRead": 5, "total": 50},
                {"provider": "noop", "model": "none",
                 "input": 0, "output": 0, "cacheRead": 0, "total": 0},
            ],
            "byProject": [
                {"path": "/work/api",
                 "input": 170, "output": 50, "cacheRead": 30, "total": 250, "chats": []},
                {"path": "/other/api",
                 "input": 60, "output": 20, "cacheRead": 10, "total": 90, "chats": []},
                {"path": serde_json::Value::Null,
                 "input": 40, "output": 10, "cacheRead": 10, "total": 60, "chats": [
                     {"chatId": "chat-gone-1",
                      "input": 30, "output": 6, "cacheRead": 4, "total": 40},
                     {"chatId": "chat-gone-2",
                      "input": 10, "output": 4, "cacheRead": 6, "total": 20},
                 ]},
                {"path": long_path,
                 "input": 1, "output": 2, "cacheRead": 0, "total": 3, "chats": []},
            ],
        })
    }

    fn breakdown_reply() -> Scripted {
        Scripted::Ok(breakdown_reply_json())
    }

    #[test]
    fn deleted_chat_subtotals_sum_to_the_group_entry() {
        let reply = decode_reply(breakdown_reply_json());
        let deleted = reply
            .by_project
            .iter()
            .find(|group| group.path.is_none())
            .expect("the deleted-chats group");
        // The legend entry's number is exactly the sum of the chats it
        // aggregates — the engine's own four-field arithmetic.
        let sum: u64 = deleted.chats.iter().map(|chat| chat.total).sum();
        assert_eq!(sum, deleted.total);
        assert_eq!(deleted.chats.len(), 2);
    }

    #[test]
    fn the_breakdown_rows_follow_engine_order_and_drop_zero_rows() {
        // The catch-all's English name is pinned under the lock.
        let _guard = crate::i18n::tests::locale_lock();
        crate::i18n::tests::reset_locale();
        let reply = decode_reply(breakdown_reply_json());

        // By model: engine order (total-descending) and the zero-total
        // model never becomes a row, so the shares stay meaningful.
        let models = fold_breakdown(&reply, BreakdownTab::Models);
        let names: Vec<&str> = models.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "openai/gpt-5.4",
                "anthropic/claude-opus",
                "openai/gpt-5-mini"
            ]
        );
        assert_eq!(models[0].tokens, 300);
        assert_eq!(models[0].input, 200);
        assert_eq!(models[0].cache_read, 40);
        assert_eq!(models[0].output, 60);

        // By project: the catch-all folds under its fixed name and keeps
        // the group's own token columns.
        let projects = fold_breakdown(&reply, BreakdownTab::Projects);
        assert_eq!(projects.len(), 4);
        assert_eq!(
            projects[2].name,
            t!("settings_providers_usage.usage.deleted_chats")
        );
        assert_eq!(projects[2].tokens, 60);
        assert_eq!(projects[2].input, 40);
    }

    #[test]
    fn breakdown_percent_rounds_to_integer_shares() {
        assert_eq!(breakdown_percent(300, 450), 67);
        assert_eq!(breakdown_percent(150, 450), 33);
        assert_eq!(breakdown_percent(1, 450), 0, "tiny shares read as 0%");
        assert_eq!(breakdown_percent(450, 450), 100);
        assert_eq!(
            breakdown_percent(0, 0),
            0,
            "an empty card divides by nothing"
        );
    }

    #[gpui::test]
    fn the_breakdown_table_opens_on_by_model_in_engine_order(cx: &mut gpui::TestAppContext) {
        let mut harness = harness(cx, vec![], breakdown_reply());

        // Default tab: By model — rows in the engine's total-descending
        // order (300 then 100 then 50), the zero-total model dropped, with
        // the column header above the first row.
        assert!(harness.present("usage-breakdown-table"));
        assert!(harness.present("usage-breakdown-header"));
        assert!(harness.present("usage-breakdown-row-0"));
        assert!(harness.present("usage-breakdown-row-1"));
        assert!(harness.present("usage-breakdown-row-2"));
        assert!(!harness.present("usage-breakdown-row-3"));
        let header = harness.bounds("usage-breakdown-header");
        let first = harness.bounds("usage-breakdown-row-0");
        let second = harness.bounds("usage-breakdown-row-1");
        assert!(header.origin.y < first.origin.y, "the header leads");
        assert!(first.origin.y < second.origin.y, "largest total first");

        // Switching tabs swaps the rows in place: the projects fixture has
        // four groups (including deleted chats and the long path).
        harness.click("usage-bd-tab-project");
        harness.pump();
        assert!(harness.present("usage-breakdown-row-0"));
        assert!(
            harness.present("usage-breakdown-row-2"),
            "deleted chats row"
        );
        assert!(harness.present("usage-breakdown-row-3"), "long path row");
    }

    #[gpui::test]
    fn a_long_path_truncates_instead_of_breaking_the_card(cx: &mut gpui::TestAppContext) {
        let mut harness = harness(cx, vec![], breakdown_reply());
        harness.click("usage-bd-tab-project");
        harness.pump();

        // The 300-character path stays on one line at the legend's own
        // width: the row truncates, never wraps, and never reflows its
        // siblings.
        let normal = harness.bounds("usage-breakdown-row-0");
        let long_row = harness.bounds("usage-breakdown-row-3");
        assert_eq!(long_row.size.width, normal.size.width);
        // A hairline's width apart at most: the last row carries no bottom
        // border, everything else is the same single-line row — the path
        // truncates, never wraps.
        assert!(
            (f32::from(long_row.size.height) - f32::from(normal.size.height)).abs() <= 1.0,
            "a long path truncates, never wraps: {:?} vs {:?}",
            long_row.size.height,
            normal.size.height
        );
        let second = harness.bounds("usage-breakdown-row-1");
        assert!(
            second.origin.y < long_row.origin.y,
            "total-descending order"
        );
    }
}
