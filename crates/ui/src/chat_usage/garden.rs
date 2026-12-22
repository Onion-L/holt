//! The Kanso Context Garden: the stones drawn as one weighted Voronoi
//! (`voronoi.rs` keeps the geometry), their labels, the hover tooltip and
//! its placement, and the hit testing behind hover, click and Escape. The
//! panel (`ContextUsagePanel`, the parent) owns the hover and selection
//! state and the shared caches; the stone palette (`KansoPalette`) stays in
//! the parent as well.

use super::*;
use crate::chat_usage::card::{estimated_mark, unreported_gap};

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
pub(super) const TOOLTIP_MAX_WIDTH: f32 = 210.0;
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

impl PanelView {
    pub(super) fn render_garden(&self, wide: bool) -> Div {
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
                    let (title_color, token_color) =
                        label_colors(cell.is_free, dim_alpha, &palette_for_query);
                    Some(stone_label(
                        stone,
                        layout,
                        title_color,
                        token_color,
                        &theme_for_query,
                    ))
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
                Some(stone_tooltip(stone, sub_line, placement, &theme_for_query))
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
}

/// A stone label's title and token colors: the Free stone's own pair, the
/// shared stone pair otherwise, both dimmed while another stone is hovered.
fn label_colors(is_free: bool, dim_alpha: f32, palette: &KansoPalette) -> (Hsla, Hsla) {
    let (title_base, token_base) = if is_free {
        (palette.free_title, palette.free_tokens)
    } else {
        (palette.stone_title, palette.stone_tokens)
    };
    (title_base.opacity(dim_alpha), token_base.opacity(dim_alpha))
}

/// One stone's label inside its cell: its short name over its token count
/// at Full, both smaller at Compact, and the count alone at TokensOnly.
fn stone_label(
    stone: &GardenStone,
    layout: &StoneLabelLayout,
    title_color: Hsla,
    token_color: Hsla,
    theme: &Theme,
) -> AnyElement {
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
                        .font_family(theme.font_mono.clone())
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
                        .font_family(theme.font_mono.clone())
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
                    .font_family(theme.font_mono.clone())
                    .line_height(px(13.0))
                    .text_size(crate::typography::ui_rems(10.0))
                    .text_color(token_color)
                    .child(tokens_text),
            );
        }
    }
    label.into_any_element()
}

/// The hover tooltip: the stone's dot, title and tokens over its share
/// line, at the placement [`tooltip_placement`] chose.
fn stone_tooltip(
    stone: &GardenStone,
    sub_line: String,
    placement: TooltipPlacement,
    theme: &Theme,
) -> AnyElement {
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
        .bg(theme.glass_overlay())
        .border_1()
        .border_color(theme.border_strong)
        .when(!theme.is_frost(), |el| el.shadow_md())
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
                                .text_color(theme.text)
                                .child(stone.title.clone()),
                        ),
                )
                .child(
                    div()
                        .flex_none()
                        .font_family(theme.font_mono.clone())
                        .line_height(px(15.0))
                        .text_size(crate::typography::ui_rems(11.0))
                        .text_color(theme.text)
                        .child(compact_tokens(stone.tokens)),
                ),
        )
        .child(
            div()
                .w_full()
                .min_w_0()
                .line_height(px(13.5))
                .text_size(crate::typography::ui_rems(10.5))
                .text_color(theme.text_muted)
                .child(sub_line),
        );
    tip.into_any_element()
}

#[cfg(test)]
mod tests;
