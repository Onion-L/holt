//! Loaders: the holt pulse loader, the three-dot pulse spinners, the busy
//! ring, and the boot loading indicators. All motion routes through
//! `crate::motion` pure helpers, so the math is unit-tested and these
//! elements are testable-by-compile.
//!
//! Rendering pattern: each cell is its own repeating element sharing one
//! period; per-cell offsets come from [`motion::staggered_phase`], so all
//! cells stay phase-locked (they start on the same frame) without a shared
//! clock. Cells animate inside fixed-size slots — opacity and inner size
//! are paint-local and never move surrounding layout. Reduced motion snaps every
//! cell to its rest state automatically (gpui `reduce_motion`).

use gpui::{
    AnyElement, App, Div, EntityId, InteractiveElement, IntoElement, ParentElement, PathBuilder,
    SharedString, Styled, canvas, div, point, px,
};

use crate::motion::{self, DOT_PULSE, HOLT_PULSE, MotionSpec, PULSE_STAGGER};
use crate::theme::{GlyphPalette, Theme};

// Shared with the terminal viewport (`holt_proto::motion`) so both animate the
// same loaders from the same numbers.
pub use holt_proto::motion::HOLT_CELLS;

/// The holt wave loader: a row of cells pulsing opacity 0.08→1 / scale 0.9→1
/// over 2.4s with a 0.15s stagger per cell.
///
/// `id` scopes the per-cell animation state — give each loader instance a
/// distinct id.
pub fn holt_loader(
    _id: &'static str,
    theme: &Theme,
    cell_px: f32,
    view: EntityId,
    cx: &mut App,
) -> impl IntoElement {
    let color = theme.text;
    let slot = cell_px;
    let delta = motion::pulse_delta(&HOLT_PULSE, view, cx);
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(slot / 2.0))
        .children((0..HOLT_CELLS).map(move |i| {
            // Fixed slot; the animated cell breathes inside it.
            div()
                .size(px(slot))
                .flex()
                .items_center()
                .justify_center()
                .child({
                    let phase = motion::staggered_phase(delta, i, PULSE_STAGGER);
                    div()
                        .rounded(px(slot / 4.0))
                        .bg(color)
                        .opacity(motion::pulse_opacity(phase))
                        .size(px(slot * motion::pulse_scale(phase)))
                })
        }))
}

pub use holt_proto::motion::GSPIN_DIM;

/// The working indicator (the old 3×3 gradient matrix, flattened): three dots
/// in a row riding one pulse wave left→right, one accent step each — the
/// theme's [`GlyphPalette`] (light→mid→deep), so the indicator follows the
/// user's accent instead of the old hardcoded sunrise brand tints. Dots rest
/// dim ([`GSPIN_DIM`]) inside fixed-size slots, so the row never shifts
/// layout. `cell_px` keeps the old matrix-cell meaning; dots run 1.75× so the
/// slimmed row keeps a similar visual mass at the call sites.
pub fn gradient_spinner(
    _id: &'static str,
    theme: &Theme,
    cell_px: f32,
    view: EntityId,
    cx: &mut App,
) -> impl IntoElement {
    let delta = motion::pulse_delta(&DOT_PULSE, view, cx);
    three_dot_pulse(delta, cell_px * 1.75, theme.glyph.rows())
}

/// Three-pulse activity dots sized for compact status slots. Its color is an
/// explicit accent-preset role supplied by the caller, tinting the dots as the
/// wave sweeps left→right.
pub fn mini_glyph_spinner(
    key: impl Into<SharedString>,
    cell_px: f32,
    palette: GlyphPalette,
    view: EntityId,
    cx: &mut App,
) -> impl IntoElement {
    mini_spinner_tinted(key, cell_px, palette.rows(), view, cx)
}

/// Grayscale variant for surfaces where an accent would pull focus (the
/// sidebar connection line): same dots, wave, and timing, color left to the
/// caller.
pub fn mini_mono_spinner(
    key: impl Into<SharedString>,
    cell_px: f32,
    tint: gpui::Hsla,
    view: EntityId,
    cx: &mut App,
) -> impl IntoElement {
    mini_spinner_tinted(key, cell_px, [tint; 3], view, cx)
}

fn mini_spinner_tinted(
    key: impl Into<SharedString>,
    cell_px: f32,
    row_tints: [gpui::Hsla; 3],
    view: EntityId,
    cx: &mut App,
) -> impl IntoElement {
    let _key = key.into();
    let delta = motion::pulse_delta(&DOT_PULSE, view, cx);
    // Compact slots: dots 1.5× the old cell unit so the wave still reads at
    // 2px-scale call sites.
    three_dot_pulse(delta, cell_px * 1.5, row_tints)
}

/// The shared three-dot pulse paint: round dots in a row, each breathing
/// opacity [`GSPIN_DIM`]→1 and scale 0.9→1 inside a FIXED-size slot, staggered
/// a third of the period so the crest hands off dot to dot. Reduce motion pins
/// [`motion::pulse_delta`] at phase 0 — three quiet dim dots, nothing
/// scheduled.
fn three_dot_pulse(delta: f32, dot_px: f32, tints: [gpui::Hsla; 3]) -> Div {
    /// Dot stagger as a fraction of the period: the wave crosses dot→dot in
    /// 400ms of the 1.2s [`DOT_PULSE`].
    const DOT_STAGGER: f32 = 1.0 / 3.0;
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(dot_px / 2.0))
        .children((0..3).map(move |i| {
            // Fixed slot; the dot breathes inside it (paint-local).
            div()
                .size(px(dot_px))
                .flex()
                .items_center()
                .justify_center()
                .child({
                    let phase = motion::staggered_phase(delta, i, DOT_STAGGER);
                    div()
                        .rounded(px(dot_px / 2.0))
                        .bg(tints[i])
                        .opacity(motion::lerp(GSPIN_DIM, 1.0, motion::pulse_wave(phase)))
                        .size(px(dot_px * motion::pulse_scale(phase)))
                })
        }))
}

/// Stroke width of [`upload_progress_ring`].
const RING_STROKE: f32 = 2.5;
/// Polyline segments for a full circle — plenty for a ≤40px ring.
const RING_SEGMENTS: f32 = 64.0;
/// One turn of [`busy_ring`], 900ms, beside [`HOLT_PULSE`] and [`DOT_PULSE`].
const BUSY_RING: MotionSpec = MotionSpec::new(900, motion::EASE);

/// Radial upload-progress ring with the percent centered — overlaid on a
/// sending echo's attachment thumbnail while its bytes cross the relay
/// (2026-08-18 "Sending… forever" report; the thumbnail is where the wait
/// visibly belongs). Fixed white-on-wash palette: the caller dims the image
/// behind it, which reads in both themes.
pub fn upload_progress_ring(percent: u8, diameter: f32) -> AnyElement {
    let frac = f32::from(percent.min(100)) / 100.0;
    div()
        .relative()
        .size(px(diameter))
        .flex()
        .items_center()
        .justify_center()
        .child(
            progress_ring(
                frac,
                diameter,
                RING_STROKE,
                gpui::hsla(0.0, 0.0, 1.0, 0.22),
                gpui::hsla(0.0, 0.0, 1.0, 0.95),
            )
            .absolute()
            .inset_0(),
        )
        .child(
            div()
                .text_size(px(9.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(gpui::hsla(0.0, 0.0, 1.0, 0.95))
                .child(SharedString::from(format!("{percent}%"))),
        )
        .into_any_element()
}

/// A bare progress ring sized to its bounds: a full `track` circle plus a
/// `fill` arc of `frac` growing clockwise from 12 o'clock. gpui paths have no
/// arc primitive, so both are stroked polylines.
pub fn progress_ring(
    frac: f32,
    diameter: f32,
    stroke: f32,
    track: gpui::Hsla,
    fill: gpui::Hsla,
) -> gpui::Canvas<()> {
    let frac = frac.clamp(0.0, 1.0);
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let center = bounds.center();
            let radius = diameter / 2.0 - stroke;
            let mut paint_arc = |sweep: f32, color: gpui::Hsla| {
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
                let mut builder = PathBuilder::stroke(px(stroke));
                builder.move_to(at(0));
                for i in 1..=steps {
                    builder.line_to(at(i));
                }
                if let Ok(path) = builder.build() {
                    window.paint_path(path, color);
                }
            };
            paint_arc(1.0, track);
            paint_arc(frac, fill);
        },
    )
    .size(px(diameter))
}

/// A loading mark: an arc of about 90° that travels around a circle. Reduced
/// motion is a static dot of the same color, in a box of the same size, and
/// schedules no frames.
pub fn busy_ring(
    key: impl Into<SharedString>,
    diameter: f32,
    stroke: f32,
    color: gpui::Hsla,
    view: EntityId,
    cx: &mut App,
) -> AnyElement {
    let key = key.into();
    let reduced = motion::reduced_motion(cx);
    let selector = if reduced {
        format!("{key}-dot")
    } else {
        format!("{key}-ring")
    };
    let frame = div()
        .relative()
        .size(px(diameter))
        .debug_selector(move || selector);
    if reduced {
        // No clock read: `pulse_delta` would return 0, but it must not run.
        let dot = diameter - 2.0 * stroke;
        frame
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .flex_none()
                    .size(px(dot))
                    .rounded(px(dot / 2.0))
                    .bg(color),
            )
            .into_any_element()
    } else {
        let phase = motion::pulse_delta(&BUSY_RING, view, cx);
        frame
            .child(
                busy_arc(phase, diameter, stroke, color)
                    .absolute()
                    .inset_0(),
            )
            .into_any_element()
    }
}

/// The traveling arc of [`busy_ring`]. No track. The sweep is a quarter turn;
/// the start angle is the pulse phase.
fn busy_arc(phase: f32, diameter: f32, stroke: f32, color: gpui::Hsla) -> gpui::Canvas<()> {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let center = bounds.center();
            let radius = diameter / 2.0 - stroke;
            let sweep = 0.25;
            let steps = ((RING_SEGMENTS * sweep).ceil() as usize).max(2);
            let start = phase * std::f32::consts::TAU;
            let at = |i: usize| {
                let theta = start + std::f32::consts::TAU * sweep * (i as f32 / steps as f32);
                point(
                    center.x + px(radius * theta.cos()),
                    center.y + px(radius * theta.sin()),
                )
            };
            let mut builder = PathBuilder::stroke(px(stroke));
            builder.move_to(at(0));
            for i in 1..=steps {
                builder.line_to(at(i));
            }
            if let Ok(path) = builder.build() {
                window.paint_path(path, color);
            }
        },
    )
    .size(px(diameter))
}

// Compile-time proof the specs referenced here stay wired to the catalog.
const _: () = {
    assert!(HOLT_PULSE.duration_ms == 2400);
    assert!(DOT_PULSE.duration_ms == 1200);
    assert!(BUSY_RING.duration_ms == 900);
};

#[cfg(test)]
mod tests {
    use gpui::{Context, IntoElement, Render, Window, px};

    use super::busy_ring;

    struct Probe;

    impl Render for Probe {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            busy_ring(
                "probe",
                14.0,
                1.5,
                gpui::hsla(0.0, 0.0, 0.5, 1.0),
                cx.entity_id(),
                cx,
            )
        }
    }

    fn near(actual: gpui::Pixels, expected: f32) {
        let actual = f32::from(actual);
        assert!(
            (actual - expected).abs() < 0.5,
            "expected {expected}±0.5, got {actual}"
        );
    }

    #[gpui::test]
    fn busy_ring_keeps_its_box_when_motion_is_reduced(cx: &mut gpui::TestAppContext) {
        let (view, visual) = cx.add_window_view(|_, _| Probe);
        visual.simulate_resize(gpui::size(px(200.0), px(200.0)));
        view.update_in(&mut *visual, |_, _, cx| cx.notify());
        visual.run_until_parked();

        let ring = visual.debug_bounds("probe-ring").expect("the arc");
        assert!(visual.debug_bounds("probe-dot").is_none());
        near(ring.size.width, 14.0);
        near(ring.size.height, 14.0);

        view.update_in(&mut *visual, |_, _, cx| {
            crate::motion::set_reduced_motion(cx, true);
            cx.notify();
        });
        visual.run_until_parked();

        let dot = visual.debug_bounds("probe-dot").expect("the static dot");
        assert!(visual.debug_bounds("probe-ring").is_none());
        near(dot.size.width, 14.0);
        near(dot.size.height, 14.0);
    }
}
