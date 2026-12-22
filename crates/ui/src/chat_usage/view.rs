//! The report's view: the summary line, the group headers and the report rows
//! with their expandable items, the text selection the window joins, and the
//! view one render pass reads. `ContextUsagePanel` (the parent) owns the
//! state and its `Render` entry builds the narrow/wide trees from this view;
//! the garden is drawn elsewhere.

use super::*;
use crate::chat_usage::report::{ReportGroup, ReportItem};

pub(super) fn summary_occupancy_parts(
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

impl ContextUsagePanel {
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
pub(super) struct PanelView {
    pub(super) report: Arc<ReportModel>,
    pub(super) palette: KansoPalette,
    pub(super) theme: Theme,
    pub(super) occupancy: Occupancy,
    pub(super) cache_hit: Option<f64>,
    pub(super) location: String,
    pub(super) expanded: HashSet<String>,
    pub(super) selected_stone: Option<String>,
    pub(super) hovered_stone: Option<String>,
    pub(super) hovered_row: Option<String>,
    pub(super) hover_local: Option<(f32, f32)>,
    pub(super) panel: Entity<ContextUsagePanel>,
    pub(super) focus_handle: FocusHandle,
    pub(super) voronoi_cache: Rc<RefCell<Option<CachedVoronoi>>>,
    pub(super) garden_bounds: Rc<Cell<Bounds<gpui::Pixels>>>,
}

pub(super) fn row_is_hovered(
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
    pub(super) fn render_summary(&self) -> gpui::Stateful<Div> {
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

    pub(super) fn render_group_header(&self, group: &ReportGroup) -> gpui::Stateful<Div> {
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

    pub(super) fn render_row(&self, row: &ReportRow, order: &mut u64) -> Div {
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

#[cfg(test)]
mod tests;
