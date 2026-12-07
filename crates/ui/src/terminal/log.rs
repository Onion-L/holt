//! A read-only process log that paints with the terminal grid.
//!
//! Background-process output is a pipe, not a PTY, so a bare `\n` arrives
//! without the `\r` a terminal would have inserted. [`NewlineNormalizer`]
//! puts that `\r` back before the bytes reach the emulator. The view scrolls
//! and follows the bottom; it does not subscribe, select, or sit in the
//! right pane yet.

use gpui::{
    Context, FocusHandle, IntoElement, KeyDownEvent, MouseButton, Render, ScrollDelta, Window, div,
    prelude::*,
};

use super::emulator::Emulator;
use super::pane::{GridGeometry, GridSnapshot};
use super::view::TerminalElement;

/// Pipe output has no tty newline translation, and the locked emulator moves
/// down on a bare `\n` without returning to column 0. Feeding that raw starts
/// each line at the previous line's last column. This inserts the missing
/// `\r`. An existing `\r\n`, and a lone `\r` used to refresh a progress line,
/// pass through.
pub(super) struct NewlineNormalizer {
    last_was_cr: bool,
}

impl NewlineNormalizer {
    pub(super) fn new() -> Self {
        Self { last_was_cr: false }
    }

    /// Byte by byte. State spans chunks, so a `\r` and a `\n` that arrive in
    /// different chunks do not gain an extra `\r`.
    pub(super) fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(chunk.len());
        for &byte in chunk {
            if byte == b'\n' && !self.last_was_cr {
                out.push(b'\r');
                self.last_was_cr = true;
            }
            out.push(byte);
            self.last_was_cr = byte == b'\r';
        }
        out
    }
}

/// Read-only log viewport. One emulator, no PTY, no keyboard input.
pub struct ProcessLogPane {
    emulator: Emulator,
    newlines: NewlineNormalizer,
    focus_handle: FocusHandle,
    geometry: Option<GridGeometry>,
}

impl ProcessLogPane {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            emulator: Emulator::new(80, 24),
            newlines: NewlineNormalizer::new(),
            focus_handle: cx.focus_handle(),
            geometry: None,
        }
    }

    pub fn focus_handle(&self) -> FocusHandle {
        self.focus_handle.clone()
    }

    /// Normalize, feed, and drop any PTY reply bytes.
    pub fn push_output(&mut self, raw: &[u8], cx: &mut Context<Self>) {
        let bytes = self.newlines.push(raw);
        let _ = self.emulator.feed(&bytes);
        cx.notify();
    }

    pub fn grid_snapshot(&self) -> GridSnapshot {
        GridSnapshot {
            lines: self.emulator.lines(),
            cursor: None,
        }
    }

    /// Remember the measured grid. Resize only when the cell count changes.
    /// Runs from prepaint, so it does not notify.
    pub fn on_grid_metrics(&mut self, geometry: GridGeometry, _cx: &mut Context<Self>) {
        let cols = geometry.cols;
        let rows = geometry.rows;
        let changed =
            self.emulator.cols() != cols as usize || self.emulator.rows() != rows as usize;
        self.geometry = Some(geometry);
        if changed {
            self.emulator.resize(cols, rows);
        }
    }

    fn scroll(&mut self, delta: i32, cx: &mut Context<Self>) {
        if delta == 0 {
            return;
        }
        self.emulator.scroll(delta);
        cx.notify();
    }

    fn scroll_to_bottom(&mut self, cx: &mut Context<Self>) {
        self.emulator.scroll_to_bottom();
        cx.notify();
    }

    fn scroll_to_top(&mut self, cx: &mut Context<Self>) {
        self.emulator
            .scroll_to_offset(self.emulator.history_lines());
        cx.notify();
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let screen = self.emulator.rows() as i32;
        match event.keystroke.key.as_str() {
            "up" => self.scroll(1, cx),
            "down" => self.scroll(-1, cx),
            "pageup" => self.scroll(screen, cx),
            "pagedown" => self.scroll(-screen, cx),
            "home" => self.scroll_to_top(cx),
            "end" => self.scroll_to_bottom(cx),
            _ => {}
        }
    }

    pub fn row_text(&self, row: usize) -> String {
        self.emulator.row_text(row)
    }

    pub fn display_offset(&self) -> usize {
        self.emulator.display_offset()
    }

    pub fn history_lines(&self) -> usize {
        self.emulator.history_lines()
    }

    pub fn cols(&self) -> usize {
        self.emulator.cols()
    }

    pub fn rows(&self) -> usize {
        self.emulator.rows()
    }
}

impl Render for ProcessLogPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.focus_handle.is_focused(window);
        div()
            .size_full()
            .id("process-log")
            .debug_selector(|| "process-log".into())
            .key_context("ProcessLog")
            .track_focus(&self.focus_handle)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    window.focus(&this.focus_handle, cx);
                }),
            )
            .on_scroll(cx.listener(|this, event: &gpui::ScrollEvent, _, cx| {
                let lines = match event.delta {
                    ScrollDelta::Lines(delta) => delta.y,
                    ScrollDelta::Pixels(delta) => {
                        f32::from(delta.y) / super::view::TERM_LINE_HEIGHT
                    }
                };
                this.scroll(lines.round() as i32, cx);
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                this.on_key_down(event, cx);
            }))
            .child(TerminalElement::log(cx.entity(), focused))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Keystroke, Point, ScrollDelta, point, px, size};

    fn key(name: &'static str) -> KeyDownEvent {
        KeyDownEvent {
            keystroke: Keystroke::parse(name).unwrap(),
            is_held: false,
            prefer_character_input: false,
        }
    }

    fn geometry(cols: u16, rows: u16) -> GridGeometry {
        GridGeometry {
            bounds: gpui::Bounds::new(point(px(0.), px(0.)), size(px(800.), px(400.))),
            origin: point(px(12.), px(12.)),
            cell_w: 8.0,
            line_h: 18.0,
            cols,
            rows,
        }
    }

    #[test]
    fn newline_normalizer_spans_chunks() {
        let mut n = NewlineNormalizer::new();
        let first = n.push(b"alpha\nbe");
        let second = n.push(b"ta\n");
        assert_eq!([first, second].concat(), b"alpha\r\nbeta\r\n");

        let mut n = NewlineNormalizer::new();
        let first = n.push(b"a\r");
        let second = n.push(b"\nb");
        assert_eq!([first, second].concat(), b"a\r\nb");

        let mut n = NewlineNormalizer::new();
        assert_eq!(n.push(b"p 10%\rp 20%"), b"p 10%\rp 20%");

        let mut n = NewlineNormalizer::new();
        assert_eq!(n.push(b"\r"), b"\r");
        assert_eq!(n.push(b""), b"");
        assert_eq!(n.push(b"\n"), b"\n");
    }

    #[gpui::test]
    fn bare_newlines_return_to_column_zero(cx: &mut gpui::TestAppContext) {
        let pane = cx.new(ProcessLogPane::new);
        pane.update(cx, |pane, cx| {
            pane.push_output(b"alpha\nbe", cx);
            pane.push_output(b"ta\n", cx);
            assert_eq!(pane.row_text(0), "alpha");
            assert_eq!(pane.row_text(1), "beta");
            pane.push_output(b"p 10%\rp 20%\r\n", cx);
            assert_eq!(pane.row_text(2), "p 20%");
        });
    }

    #[gpui::test]
    fn scrolled_back_view_stays_put_when_more_output_arrives(cx: &mut gpui::TestAppContext) {
        let pane = cx.new(ProcessLogPane::new);
        pane.update(cx, |pane, cx| {
            pane.on_grid_metrics(geometry(80, 5), cx);
            for i in 1..=30 {
                pane.push_output(format!("{i}\n").as_bytes(), cx);
            }
            assert_eq!(pane.display_offset(), 0);
            assert_eq!(pane.row_text(3), "30");
            pane.scroll(3, cx);
            assert_eq!(pane.display_offset(), 3);
            let visible: Vec<_> = (0..5).map(|row| pane.row_text(row)).collect();
            pane.push_output(b"31\n", cx);
            // A line that arrives while scrolled grows the offset by that line,
            // which is how the emulator keeps these five rows on screen.
            assert_eq!(pane.display_offset(), 4);
            let after: Vec<_> = (0..5).map(|row| pane.row_text(row)).collect();
            assert_eq!(after, visible);
            assert!(!after.iter().any(|row| row == "31"));
            pane.scroll_to_bottom(cx);
            assert_eq!(pane.display_offset(), 0);
            assert_eq!(pane.row_text(3), "31");
        });
    }

    #[gpui::test]
    fn grid_metrics_resize_the_emulator(cx: &mut gpui::TestAppContext) {
        let pane = cx.new(ProcessLogPane::new);
        pane.update(cx, |pane, cx| {
            pane.on_grid_metrics(geometry(100, 10), cx);
            assert_eq!(pane.geometry.map(|g| g.cols), Some(100));
            assert_eq!(pane.cols(), 100);
            assert_eq!(pane.rows(), 10);
            pane.on_grid_metrics(geometry(100, 10), cx);
            assert_eq!(pane.cols(), 100);
            assert_eq!(pane.rows(), 10);
        });
    }

    #[gpui::test]
    fn keys_and_wheel_do_not_change_line_text(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| cx.set_global(crate::theme::Theme::default()));
        let (view, visual) = cx.add_window_view(|_, cx| ProcessLogPane::new(cx));
        view.update_in(&mut *visual, |pane, window, cx| {
            pane.push_output(b"alpha\nbeta\n", cx);
            window.focus(&pane.focus_handle, cx);
        });
        visual.run_until_parked();
        let before: Vec<String> = view.read_with(visual, |pane, _| {
            (0..pane.rows()).map(|row| pane.row_text(row)).collect()
        });
        visual.simulate_keystrokes("l s enter");
        visual.simulate_event(gpui::ScrollEvent {
            position: point(px(40.), px(40.)),
            delta: ScrollDelta::Lines(Point { x: 0.0, y: 3.0 }),
            ..Default::default()
        });
        view.update(visual, |pane, cx| {
            pane.on_key_down(&key("l"), cx);
            pane.on_key_down(&key("s"), cx);
            pane.on_key_down(&key("enter"), cx);
        });
        let after: Vec<String> = view.read_with(visual, |pane, _| {
            (0..pane.rows()).map(|row| pane.row_text(row)).collect()
        });
        assert_eq!(after, before);
        assert_eq!(after[0], "alpha");
        assert_eq!(after[1], "beta");
    }
}
