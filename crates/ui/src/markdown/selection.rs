//! Text selection for a scrolling surface on GPUI Kit's window selection
//! (ADR-selection-participant-is-the-scrolling-surface).
//!
//! A surface — the transcript, a diff, a preview — is ONE participant in the
//! window selection, however many text elements it paints. The Kit retires a
//! selection once the participant holding an end of it leaves the window,
//! and a virtualized list unmounts rows as they scroll away: a participant
//! per element would lose its selection as soon as the row the drag started
//! in scrolled out. The surface outlives its rows instead. Each text element
//! reports its laid-out run as it paints; a canvas painted after them all
//! publishes the runs (the Kit's hit testing, word and line units) and
//! registers the surface with the scroll container's whole content as its
//! bounds — so the Kit's two ends are points in that content and follow the
//! text as it scrolls.
//!
//! Copy reads the spans recorded here: what each element contributed the
//! last frame it painted, kept while the element's rows lie between the
//! selection's ends.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

use gpui::base::{GlobalState, TextSelectionHandle, TextSelectionRegistration, TextSelectionRun};
use gpui::{
    AnyElement, App, BorderStyle, Bounds, HitboxBehavior, Hsla, IntoElement, Pixels, Point,
    ScrollHandle, SharedString, Styled as _, Subscription, TextLayout, Window, canvas, point, px,
    quad, transparent_black,
};

use super::render::range_rects;

/// The raw↔display mapping for one element whose display text projects
/// chips. Plain display segments between chips are byte-identical to raw;
/// only the chip boxes differ.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyMap {
    /// The element's raw (canonical) text.
    pub raw: String,
    /// `(display range, raw range)` per chip, ascending.
    pub chips: Vec<(Range<usize>, Range<usize>)>,
}

impl CopyMap {
    /// Map a display byte offset to a raw byte offset. Plain segments
    /// translate 1:1; offsets inside a chip snap to the nearer chip edge
    /// (mirroring the composer's `display_to_raw`).
    pub fn to_raw(&self, display: usize) -> usize {
        let mut raw_at = 0usize;
        let mut display_prev = 0usize;
        for (display_range, raw_range) in &self.chips {
            if display <= display_range.start {
                return raw_at + (display - display_prev);
            }
            if display < display_range.end {
                return if display - display_range.start < display_range.len() / 2 {
                    raw_range.start
                } else {
                    raw_range.end
                };
            }
            raw_at = raw_range.end;
            display_prev = display_range.end;
        }
        raw_at + (display - display_prev)
    }

    /// The raw range a display selection covers.
    pub fn raw_range(&self, display: Range<usize>) -> Range<usize> {
        self.to_raw(display.start)..self.to_raw(display.end)
    }
}

/// One scrolling surface's text, as a participant of the window selection.
pub(crate) struct SelectionSurface {
    handle: TextSelectionHandle,
    state: Rc<RefCell<State>>,
}

#[derive(Default)]
struct State {
    /// What the surface's text painted this frame, in paint order — which,
    /// for a document, is reading order.
    painted: Vec<Painted>,
    /// The text each element last contributed to the selection, by key.
    /// An element that scrolled away keeps its entry: copy still has it.
    spans: HashMap<SharedString, Span>,
    /// The window that repaints when the selection moves, and the
    /// subscription that asks it to.
    refresh: Option<(gpui::WindowId, Subscription)>,
}

struct Painted {
    key: SharedString,
    run: TextSelectionRun,
    copy: Option<CopyMap>,
}

/// One element's share of the selected text, placed where the element sits
/// in the surface's content.
struct Span {
    text: String,
    top: f32,
    bottom: f32,
    left: f32,
}

/// The whole content of a scroll container, in window coordinates, from what
/// it shows: its visible `viewport`, how far `scrolled` down it is, and the
/// `max` it can still scroll.
pub(crate) fn content_bounds(
    viewport: Bounds<Pixels>,
    scrolled: Pixels,
    max: Pixels,
) -> Bounds<Pixels> {
    let scrolled = f32::from(scrolled);
    Bounds::from_corners(
        point(viewport.left(), viewport.top() - px(scrolled)),
        point(
            viewport.right(),
            viewport.bottom() + px((f32::from(max) - scrolled).max(0.0)),
        ),
    )
}

/// [`content_bounds`] for a `track_scroll` container. A `ScrollHandle`
/// offsets its content by a negative amount as it scrolls down.
pub(crate) fn scroll_content(handle: &ScrollHandle) -> Bounds<Pixels> {
    content_bounds(handle.bounds(), -handle.offset().y, handle.max_offset().y)
}

impl SelectionSurface {
    pub(crate) fn new(cx: &mut App) -> Rc<Self> {
        let state = Rc::new(RefCell::new(State::default()));
        let handle = TextSelectionHandle::new("", cx);
        let copy_from = state.clone();
        handle.copy_with(move |_| copy_from.borrow().selected_text(), cx);
        Rc::new(Self { handle, state })
    }

    /// Painted before the surface's content: starts this frame's record of
    /// it.
    pub(crate) fn frame_start(self: &Rc<Self>) -> AnyElement {
        let state = self.state.clone();
        canvas(
            |_, _, _| (),
            move |_, _, _, _| state.borrow_mut().painted.clear(),
        )
        .absolute()
        .w(px(0.0))
        .h(px(0.0))
        .into_any_element()
    }

    /// Painted after the surface's content, and before what overlays it:
    /// publishes what it painted and registers the surface for the frame.
    /// `viewport` is the scroll container's visible bounds and `content` its
    /// whole content ([`content_bounds`]), both in window coordinates.
    pub(crate) fn frame_end(
        self: &Rc<Self>,
        viewport: Bounds<Pixels>,
        content: Bounds<Pixels>,
    ) -> AnyElement {
        let surface = self.clone();
        canvas(
            // A hitbox is inserted during prepaint; the paint then has every
            // run of the frame to register it with.
            move |_, window, _| window.insert_hitbox(viewport, HitboxBehavior::Normal),
            move |_, hitbox, window, cx| surface.finish(hitbox, content, window, cx),
        )
        .absolute()
        .w(px(0.0))
        .h(px(0.0))
        .into_any_element()
    }

    fn finish(
        &self,
        hitbox: gpui::Hitbox,
        content: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let mut state = self.state.borrow_mut();
        let runs: Vec<TextSelectionRun> = state
            .painted
            .iter()
            .map(|painted| painted.run.clone())
            .collect();
        // The Kit finds words and lines in the runs a participant last
        // reported, so the frame ends on all of the surface's.
        let projection = self.handle.update_runs(&runs, cx);
        // The selection's two ends, in content coordinates: what decides
        // whether an element no longer painted is still selected.
        let band = self
            .handle
            .snapshot(cx)
            .and_then(|snapshot| snapshot.window_points())
            .map(|points| {
                let anchor = points.anchor() - content.origin;
                let cursor = points.cursor() - content.origin;
                (
                    f32::from(anchor.y.min(cursor.y)),
                    f32::from(anchor.y.max(cursor.y)),
                )
            });
        let updates: Vec<(SharedString, Option<Span>)> = runs
            .iter()
            .zip(projection.ranges())
            .zip(state.painted.iter())
            .map(|((run, range), painted)| {
                let bounds = run.bounds();
                let span = range
                    .clone()
                    .filter(|range| !range.is_empty())
                    .map(|range| {
                        // A chip-projected element copies its canonical text.
                        let text = match painted.copy.as_ref() {
                            Some(copy) => copy.raw[copy.raw_range(range)].to_string(),
                            None => run.text()[range].to_string(),
                        };
                        Span {
                            text,
                            top: f32::from(bounds.top() - content.top()),
                            bottom: f32::from(bounds.bottom() - content.top()),
                            left: f32::from(bounds.left() - content.left()),
                        }
                    });
                (painted.key.clone(), span)
            })
            .collect();
        for (key, span) in updates {
            match span {
                Some(span) => {
                    state.spans.insert(key, span);
                }
                None => {
                    state.spans.remove(&key);
                }
            }
        }
        // An element that scrolled away keeps its span only while the
        // selection still spans its rows — the Kit's own test for a run.
        match band {
            Some((top, bottom)) => state
                .spans
                .retain(|_, span| span.bottom > top && span.top <= bottom),
            None => state.spans.clear(),
        }

        self.handle.register(
            TextSelectionRegistration::new(hitbox, content)
                .with_text_bounds(
                    state
                        .painted
                        .iter()
                        .map(|painted| painted.run.bounds())
                        .collect(),
                )
                .with_rendered_element(&self.handle, window, cx),
            window,
            cx,
        );
        // The Kit moves the selection between frames; a wash follows it on
        // the next one.
        let window_id = window.window_handle().window_id();
        if state
            .refresh
            .as_ref()
            .is_none_or(|(id, _)| *id != window_id)
        {
            let subscription = self.handle.refresh_window_on_change(window, cx);
            state.refresh = Some((window_id, subscription));
        }
    }

    /// A text element's share of the work as it paints: the selection wash
    /// under its glyphs, from the Kit's projection onto this one run, and
    /// the run's report for the frame.
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn paint(
        &self,
        key: SharedString,
        text: SharedString,
        layout: &TextLayout,
        copy: Option<CopyMap>,
        wash: Hsla,
        window: &mut Window,
        cx: &mut App,
    ) {
        let run = TextSelectionRun::new(text, layout.clone(), layout.bounds());
        let projection = self.handle.update_runs(std::slice::from_ref(&run), cx);
        if let Some(range) = projection.ranges().first().cloned().flatten() {
            for rect in range_rects(layout, &range, 0.0, 0.0) {
                window.paint_quad(quad(
                    rect,
                    px(0.0),
                    wash,
                    px(0.0),
                    transparent_black(),
                    BorderStyle::default(),
                ));
            }
        }
        self.state
            .borrow_mut()
            .painted
            .push(Painted { key, run, copy });
    }

    /// The surface's own mouse-down: a press on no text starts no selection.
    /// The Kit would otherwise anchor one at the nearest text and drag it
    /// along — and auto-scroll for it at the edges.
    pub(crate) fn note_press(&self, position: Point<Pixels>, cx: &mut App) {
        let on_text = self
            .state
            .borrow()
            .painted
            .iter()
            .any(|painted| painted.run.bounds().contains(&position));
        if !on_text {
            // The layer initializes it with the window's first frame; a
            // surface may be mounted without one (tests, embeds).
            GlobalState::init(cx);
            GlobalState::suppress_text_selection(cx);
        }
    }

    /// The text the surface painted this frame — each element's text and
    /// bounds — for tests that need a gesture to land on real text.
    #[cfg(test)]
    pub(crate) fn painted_text(&self) -> Vec<(SharedString, Bounds<Pixels>)> {
        self.state
            .borrow()
            .painted
            .iter()
            .map(|painted| (painted.run.text().clone(), painted.run.bounds()))
            .collect()
    }

    /// What a copy of the selection takes from this surface: its elements'
    /// shares in reading order, top to bottom and left to right.
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    pub(crate) fn selected_text(&self) -> String {
        self.state.borrow().selected_text()
    }
}

impl State {
    fn selected_text(&self) -> String {
        let mut spans: Vec<&Span> = self.spans.values().collect();
        spans.sort_by(|a, b| {
            a.top
                .total_cmp(&b.top)
                .then_with(|| a.left.total_cmp(&b.left))
        });
        spans
            .iter()
            .map(|span| span.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(text: &str, top: f32, left: f32) -> Span {
        Span {
            text: text.into(),
            top,
            bottom: top + 20.0,
            left,
        }
    }

    /// Reading order is rows top to bottom, and inside a row left to right.
    #[test]
    fn spans_copy_in_reading_order() {
        let mut state = State::default();
        state.spans.insert("c".into(), span("third", 60.0, 0.0));
        state
            .spans
            .insert("right".into(), span("right", 20.0, 400.0));
        state.spans.insert("a".into(), span("first", 0.0, 0.0));
        state.spans.insert("left".into(), span("left", 20.0, 0.0));
        assert_eq!(state.selected_text(), "first\nleft\nright\nthird");
    }

    #[test]
    fn copy_map_offsets_track_chip_lengths() {
        let map = CopyMap {
            raw: "aa [x](long-target) bb [y](t) cc".into(),
            chips: vec![(3..6, 3..19), (10..13, 23..29)],
        };
        assert_eq!(map.to_raw(0), 0);
        assert_eq!(map.to_raw(4), 19);
        assert_eq!(map.raw_range(13..16), 29..32);
    }

    #[test]
    fn content_bounds_span_what_the_scroll_can_reach() {
        let viewport =
            Bounds::from_corners(point(px(10.0), px(100.0)), point(px(210.0), px(300.0)));
        // Unscrolled, 500px still below the fold.
        let content = content_bounds(viewport, px(0.0), px(500.0));
        assert_eq!(content.top(), px(100.0));
        assert_eq!(content.bottom(), px(800.0));
        // Scrolled 300: the content starts 300 above the viewport and has
        // 200 left below it.
        let content = content_bounds(viewport, px(300.0), px(500.0));
        assert_eq!(content.top(), px(-200.0));
        assert_eq!(content.bottom(), px(500.0));
        assert_eq!(content.left(), px(10.0));
        assert_eq!(content.right(), px(210.0));
    }
    // ---- through the Kit's window selection ----

    use super::super::parser::parse_full;
    use super::super::render::{RenderOptions, render_tree};
    use gpui::base::{TextSelection, TextSelectionLayer};
    use gpui::{
        Context, MouseButton, MouseDownEvent, MouseUpEvent, StyledText, TestAppContext,
        VisualTestContext, div, prelude::*, size,
    };
    use std::cell::Cell;

    /// Three markdown rows on one scrolling surface — a 400×80 viewport, so
    /// a blank strip shows below the 66px of rows — under the shell's
    /// selection layer. `gone` stands for rows the list unmounts, the first
    /// and the last; a placeholder keeps the others where they were.
    struct SurfaceHost {
        selection: Rc<SelectionSurface>,
        scroll: ScrollHandle,
        gone: Rc<Cell<u8>>,
    }

    impl gpui::Render for SurfaceHost {
        fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let theme = crate::theme::Theme::default();
            let opts = |key: &str| RenderOptions {
                selection: Some(self.selection.clone()),
                ..RenderOptions::settled(key.into())
            };
            let row = |key: &str, text: &str| {
                render_tree(
                    &parse_full(text),
                    &opts(key),
                    &theme,
                    window,
                    &|_| None,
                    &|_, _| None,
                )
            };
            let press = {
                let selection = self.selection.clone();
                move |event: &MouseDownEvent, _: &mut Window, cx: &mut App| {
                    selection.note_press(event.position, cx);
                }
            };
            let standing = |key: &str, text: &str, bit: u8| {
                if self.gone.get() & bit == 0 {
                    row(key, text)
                } else {
                    div().h(px(22.0)).flex_none().into_any_element()
                }
            };
            div().size_full().child(TextSelectionLayer).child(
                div()
                    .id("surface")
                    .debug_selector(|| "surface".into())
                    .w(px(400.0))
                    .h(px(80.0))
                    .flex()
                    .flex_col()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .on_mouse_down(MouseButton::Left, press)
                    .child(self.selection.frame_start())
                    .child(standing("row-a", "alpha first row", 1))
                    .child(row("row-b", "second row beta"))
                    .child(standing("row-c", "third row gamma", 2))
                    .child(div().h(px(300.0)).flex_none())
                    .child(
                        self.selection
                            .frame_end(self.scroll.bounds(), scroll_content(&self.scroll)),
                    ),
            )
        }
    }

    /// The surface mounted as a window, with the pointer resting on it
    /// between two painted frames — where a real gesture starts.
    fn mount(cx: &mut TestAppContext) -> (Rc<Cell<u8>>, VisualTestContext) {
        let gone = Rc::new(Cell::new(0));
        let window = cx.add_window({
            let gone = gone.clone();
            move |_, cx| SurfaceHost {
                selection: SelectionSurface::new(cx),
                scroll: ScrollHandle::new(),
                gone,
            }
        });
        let mut visual = VisualTestContext::from_window(*window, cx);
        hover(&mut visual, point(px(200.0), px(30.0)));
        (gone, visual)
    }

    fn hover(visual: &mut VisualTestContext, at: Point<Pixels>) {
        let _ = visual.debug_bounds("surface");
        visual.simulate_mouse_move(at, None, Default::default());
        visual.update(|window, cx| {
            let _ = window.draw(cx);
        });
    }

    fn drag(visual: &mut VisualTestContext, start: Point<Pixels>, end: Point<Pixels>) {
        hover(visual, start);
        visual.simulate_mouse_down(start, MouseButton::Left, Default::default());
        visual.simulate_mouse_move(end, MouseButton::Left, Default::default());
        visual.simulate_mouse_up(end, MouseButton::Left, Default::default());
    }

    /// What Cmd+C would take: the window's selection, after a frame painted it.
    fn copied(visual: &mut VisualTestContext) -> String {
        visual.update(|window, cx| {
            let _ = window.draw(cx);
            TextSelection::selected_text(window, cx)
        })
    }

    fn has_selection(visual: &mut VisualTestContext) -> bool {
        visual.update(|window, cx| {
            let _ = window.draw(cx);
            TextSelection::has_selection(window, cx)
        })
    }

    /// A row's middle: the rows are 22px tall, the first at the top.
    const fn row(n: usize) -> Pixels {
        px(n as f32 * 22.0 + 11.0)
    }

    #[gpui::test]
    fn a_drag_across_rows_copies_them_in_reading_order(cx: &mut TestAppContext) {
        let (_gone, mut visual) = mount(cx);
        // The first row's first glyph through the last row's last.
        drag(
            &mut visual,
            point(px(2.0), row(0)),
            point(px(398.0), row(2)),
        );
        assert_eq!(
            copied(&mut visual),
            "alpha first row\nsecond row beta\nthird row gamma"
        );
    }

    /// The Kit retires a selection whose participant leaves the window, which
    /// is why a surface — not an element — is the participant: a row the list
    /// unmounts keeps its share while the selection still spans it, and loses
    /// it with the next selection.
    #[gpui::test]
    fn an_unmounted_row_keeps_its_share_while_the_selection_spans_it(cx: &mut TestAppContext) {
        let (gone, mut visual) = mount(cx);
        drag(
            &mut visual,
            point(px(2.0), row(0)),
            point(px(398.0), row(2)),
        );
        // The list unmounts the first and the last row — the drag's two ends.
        gone.set(3);
        assert_eq!(
            copied(&mut visual),
            "alpha first row\nsecond row beta\nthird row gamma"
        );

        drag(
            &mut visual,
            point(px(2.0), row(1)),
            point(px(398.0), row(1)),
        );
        assert_eq!(copied(&mut visual), "second row beta");
    }

    /// Within one gesture: rows the list unmounts fall out of the copy as
    /// soon as the drag's end no longer reaches them.
    #[gpui::test]
    fn an_unmounted_row_leaves_the_selection_with_its_span(cx: &mut TestAppContext) {
        let (gone, mut visual) = mount(cx);
        let (start, far, back) = (
            point(px(2.0), row(0)),
            point(px(398.0), row(2)),
            point(px(398.0), row(1)),
        );
        hover(&mut visual, start);
        visual.simulate_mouse_down(start, MouseButton::Left, Default::default());
        visual.simulate_mouse_move(far, MouseButton::Left, Default::default());
        gone.set(3);
        assert_eq!(
            copied(&mut visual),
            "alpha first row\nsecond row beta\nthird row gamma"
        );
        // Still pressed: the end comes back up one row, past the unmounted last one.
        visual.simulate_mouse_move(back, MouseButton::Left, Default::default());
        assert_eq!(copied(&mut visual), "alpha first row\nsecond row beta");
        visual.simulate_mouse_up(back, MouseButton::Left, Default::default());
    }

    /// A drag held at the viewport's bottom edge scrolls the surface — the
    /// Kit's auto-scroll rides on the content bounds the surface registers.
    #[gpui::test]
    fn a_drag_held_at_the_edge_scrolls_the_surface(cx: &mut TestAppContext) {
        let window = cx.add_window({
            let gone = Rc::new(Cell::new(0));
            move |_, cx| SurfaceHost {
                selection: SelectionSurface::new(cx),
                scroll: ScrollHandle::new(),
                gone,
            }
        });
        let mut visual = VisualTestContext::from_window(*window, cx);
        let scroll = visual.update(|window, cx| {
            let _ = window.draw(cx);
            window
                .root::<SurfaceHost>()
                .unwrap()
                .unwrap()
                .read(cx)
                .scroll
                .clone()
        });
        let start = point(px(2.0), row(0));
        hover(&mut visual, start);
        visual.simulate_mouse_down(start, MouseButton::Left, Default::default());
        visual.simulate_mouse_move(
            point(px(200.0), px(79.0)),
            MouseButton::Left,
            Default::default(),
        );
        // The drag's reach before anything moves: the three rows whole.
        const SELECTED: &str = "alpha first row\nsecond row beta\nthird row gamma";
        assert_eq!(copied(&mut visual), SELECTED);

        // The Kit's auto-scroll ticks on the background clock: 16ms a step.
        // A `ScrollHandle` offsets its content negatively as it scrolls down.
        for _ in 0..8 {
            visual
                .executor()
                .advance_clock(std::time::Duration::from_millis(16));
            visual.run_until_parked();
        }
        visual.simulate_mouse_up(
            point(px(200.0), px(79.0)),
            MouseButton::Left,
            Default::default(),
        );
        assert!(
            scroll.offset().y < px(0.0),
            "scrolled by the drag: {:?}",
            scroll.offset()
        );
        // The selection moved with its text.
        assert_eq!(copied(&mut visual), SELECTED);
    }

    #[gpui::test]
    fn a_press_on_no_text_starts_no_selection(cx: &mut TestAppContext) {
        let (_gone, mut visual) = mount(cx);
        // From the blank strip below the last row (the viewport is 80px
        // tall, the rows 66) up into the second row's text.
        drag(
            &mut visual,
            point(px(200.0), px(73.0)),
            point(px(200.0), row(1)),
        );
        assert!(!has_selection(&mut visual));
        assert_eq!(copied(&mut visual), "");
    }

    #[gpui::test]
    fn a_double_click_selects_the_word(cx: &mut TestAppContext) {
        let (_gone, mut visual) = mount(cx);
        let at = point(px(4.0), row(0));
        hover(&mut visual, at);
        visual.simulate_event(MouseDownEvent {
            position: at,
            modifiers: Default::default(),
            button: MouseButton::Left,
            click_count: 2,
            first_mouse: false,
        });
        visual.simulate_event(MouseUpEvent {
            position: at,
            modifiers: Default::default(),
            button: MouseButton::Left,
            click_count: 2,
        });
        assert_eq!(copied(&mut visual), "alpha");
    }

    /// A chip-projected element — the user bubble's shape — copies its
    /// canonical Markdown, not the labels on screen.
    #[gpui::test]
    fn a_chip_projected_element_copies_its_raw_markdown(cx: &mut TestAppContext) {
        const DISPLAY: &str = "see \u{a0}@composer.rs\u{a0} now";
        struct ChipHost {
            selection: Rc<SelectionSurface>,
        }
        impl gpui::Render for ChipHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let text: SharedString = DISPLAY.into();
                let styled = StyledText::new(text.clone());
                let layout = styled.layout().clone();
                let map = CopyMap {
                    raw: "see [composer.rs](holt-file:src/composer.rs) now".into(),
                    chips: vec![(4..20, 4..44)],
                };
                let selection = self.selection.clone();
                let wash = crate::theme::Theme::default().selection;
                let underlay = canvas(
                    |_, _, _| (),
                    move |_, _, window, cx| {
                        selection.paint(
                            "chip".into(),
                            text.clone(),
                            &layout,
                            Some(map.clone()),
                            wash,
                            window,
                            cx,
                        );
                    },
                )
                .absolute()
                .size_full();
                let bounds = Bounds::new(point(px(0.0), px(0.0)), size(px(400.0), px(24.0)));
                div().size_full().child(TextSelectionLayer).child(
                    div()
                        .id("chip")
                        .debug_selector(|| "chip".into())
                        .w(px(400.0))
                        .relative()
                        .child(self.selection.frame_start())
                        .child(underlay)
                        .child(styled)
                        .child(self.selection.frame_end(bounds, bounds)),
                )
            }
        }
        let window = cx.add_window(|_, cx| ChipHost {
            selection: SelectionSurface::new(cx),
        });
        let mut visual = VisualTestContext::from_window(*window, cx);
        drag(
            &mut visual,
            point(px(1.0), px(11.0)),
            point(px(399.0), px(11.0)),
        );
        assert_eq!(
            copied(&mut visual),
            "see [composer.rs](holt-file:src/composer.rs) now"
        );
    }
}
