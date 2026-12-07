//! A read-only process log that paints with the terminal grid.
//!
//! Background-process output is a pipe, not a PTY, so a bare `\n` arrives
//! without the `\r` a terminal would have inserted. [`NewlineNormalizer`]
//! puts that `\r` back before the bytes reach the emulator. The view scrolls
//! and follows the bottom; it does not subscribe, select, or sit in the
//! right pane yet.

use std::time::Duration;

use gpui::{
    AnyElement, Context, Entity, FocusHandle, IntoElement, KeyDownEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, Render, ScrollDelta, Task, Window,
    div, prelude::*,
};
use holt_proto::TerminalEvent;

use crate::i18n::t;
use crate::state::AppState;

use super::emulator::{Emulator, GridPoint, SCROLLBACK_LINES, SelectionType, Side};
use super::pane::{self, GridGeometry, GridSnapshot, SelectionDrag};
use super::view::{self, TerminalElement};

/// Where the process-log subscription stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamState {
    /// The subscription is open and frames are still arriving.
    Live,
    /// The process `Exit` event has been applied.
    Complete,
    /// The stream closed before `Exit`. Retry resumes from the last seq.
    Interrupted,
    /// There is no engine, or the server rejected the subscription.
    Unavailable,
}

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
    selection_drag: Option<SelectionDrag>,
    state: Entity<AppState>,
    process_id: String,
    last_seq: u64,
    stream: StreamState,
    exited: Option<i32>,
    history_full: bool,
    task: Option<Task<()>>,
}

impl ProcessLogPane {
    pub fn new(state: Entity<AppState>, process_id: String, cx: &mut Context<Self>) -> Self {
        let mut pane = Self {
            emulator: Emulator::new(80, 24),
            newlines: NewlineNormalizer::new(),
            focus_handle: cx.focus_handle(),
            geometry: None,
            selection_drag: None,
            state,
            process_id,
            last_seq: 0,
            stream: StreamState::Live,
            exited: None,
            history_full: false,
            task: None,
        };
        pane.subscribe(cx);
        pane
    }

    pub fn stream_state(&self) -> StreamState {
        self.stream
    }

    pub fn history_full(&self) -> bool {
        self.history_full
    }

    pub fn geometry(&self) -> Option<GridGeometry> {
        self.geometry
    }

    pub fn selected_text(&self) -> Option<String> {
        self.emulator.selection_text()
    }

    pub fn focus_handle(&self) -> FocusHandle {
        self.focus_handle.clone()
    }

    /// Normalize, feed, and drop any PTY reply bytes.
    pub fn push_output(&mut self, raw: &[u8], cx: &mut Context<Self>) {
        let bytes = self.newlines.push(raw);
        let _ = self.emulator.feed(&bytes);
        if self.emulator.history_lines() >= SCROLLBACK_LINES {
            self.history_full = true;
        }
        cx.notify();
    }

    fn subscribe(&mut self, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.stream = StreamState::Unavailable;
            self.task = None;
            cx.notify();
            return;
        };
        let process_id = self.process_id.clone();
        let after_seq = self.last_seq;
        self.task = Some(cx.spawn(async move |this, cx| {
            let subscribed = engine
                .client()
                .subscribe_checked(
                    holt_rpc::methods::SUBSCRIBE_BACKGROUND_PROCESS,
                    serde_json::json!({ "processId": process_id, "afterSeq": after_seq }),
                )
                .await;
            let mut rx = match subscribed {
                Ok(rx) => rx,
                Err(err) => {
                    tracing::warn!(error = %err, "SubscribeBackgroundProcess failed");
                    let _ = this.update(cx, |pane, cx| {
                        pane.stream = StreamState::Unavailable;
                        cx.notify();
                    });
                    return;
                }
            };
            let _ = this.update(cx, |pane, cx| {
                pane.stream = StreamState::Live;
                cx.notify();
            });
            let mut frame_bytes = 0usize;
            while let Some(value) = rx.recv().await {
                let event: TerminalEvent = match serde_json::from_value(value) {
                    Ok(event) => event,
                    Err(err) => {
                        tracing::warn!(error = %err, "process log: malformed stream frame");
                        continue;
                    }
                };
                if let TerminalEvent::Data { data, .. } = &event {
                    frame_bytes += data.len();
                }
                let is_exit = matches!(event, TerminalEvent::Exit { .. });
                if this.update(cx, |pane, cx| pane.apply(event, cx)).is_err() {
                    return;
                }
                if is_exit {
                    return;
                }
                if frame_bytes >= 64 * 1024 {
                    frame_bytes = 0;
                    cx.background_executor()
                        .timer(Duration::from_millis(1))
                        .await;
                }
            }
            let _ = this.update(cx, |pane, cx| {
                if pane.stream != StreamState::Complete {
                    pane.stream = StreamState::Interrupted;
                    cx.notify();
                }
            });
        }));
    }

    fn apply(&mut self, event: TerminalEvent, cx: &mut Context<Self>) {
        match event {
            TerminalEvent::Data { seq, data } => {
                if seq <= self.last_seq {
                    return;
                }
                self.last_seq = seq;
                self.push_output(&pane::decode_base64(&data), cx);
            }
            TerminalEvent::Gap { seq } => {
                self.last_seq = seq;
                let line = format!("{}\r\n", t!("terminal_panel.log_output_evicted"));
                let _ = self.emulator.feed(line.as_bytes());
                cx.notify();
            }
            TerminalEvent::Exit { seq, exit_code, .. } => {
                self.last_seq = seq;
                self.exited = Some(exit_code);
                self.stream = StreamState::Complete;
                let _ = self.emulator.feed(&pane::exit_message(exit_code));
                cx.notify();
            }
        }
    }

    fn stream_banner(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        match self.stream {
            StreamState::Interrupted => Some(
                div()
                    .debug_selector(|| "process-log-interrupted".into())
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(t!("terminal_panel.log_interrupted").to_string())
                    .child(
                        div()
                            .id("process-log-retry")
                            .debug_selector(|| "process-log-retry".into())
                            .child(t!("terminal_panel.log_retry").to_string())
                            .on_click(cx.listener(|this, _, _, cx| this.subscribe(cx))),
                    )
                    .into_any_element(),
            ),
            StreamState::Unavailable => Some(
                div()
                    .debug_selector(|| "process-log-unavailable".into())
                    .child(t!("terminal_panel.log_unavailable").to_string())
                    .into_any_element(),
            ),
            StreamState::Live | StreamState::Complete => None,
        }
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

    fn grid_point_at(&self, position: Point<Pixels>) -> Option<(GridPoint, Side)> {
        let geometry = self.geometry?;
        let hit = view::cell_at(
            f32::from(position.x - geometry.origin.x),
            f32::from(position.y - geometry.origin.y),
            geometry.cell_w,
            geometry.line_h,
            geometry.cols as usize,
            geometry.rows as usize,
        );
        Some((self.emulator.grid_point(hit.row, hit.col), hit.side))
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        if event.button != MouseButton::Left {
            return;
        }
        let Some((point, side)) = self.grid_point_at(event.position) else {
            return;
        };
        let ty = match event.click_count {
            0 => return,
            1 => SelectionType::Simple,
            2 => SelectionType::Semantic,
            _ => SelectionType::Lines,
        };
        if ty == SelectionType::Simple {
            if event.modifiers.shift && self.emulator.has_selection() {
                self.emulator.update_selection(point, side);
                self.selection_drag = Some(SelectionDrag {
                    origin: event.position,
                    position: event.position,
                    armed: true,
                });
                cx.notify();
                return;
            }
            self.emulator.clear_selection();
            self.selection_drag = Some(SelectionDrag {
                origin: event.position,
                position: event.position,
                armed: false,
            });
        } else {
            self.emulator.start_selection(ty, point, side);
            self.selection_drag = Some(SelectionDrag {
                origin: event.position,
                position: event.position,
                armed: true,
            });
        }
        cx.notify();
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        if !event.dragging() {
            return;
        }
        let Some(mut drag) = self.selection_drag else {
            return;
        };
        drag.position = event.position;
        self.selection_drag = Some(drag);
        if !drag.armed {
            let dx = f32::from(event.position.x - drag.origin.x);
            let dy = f32::from(event.position.y - drag.origin.y);
            if dx.hypot(dy) < view::SELECTION_DRAG_THRESHOLD {
                return;
            }
            let Some((anchor, side)) = self.grid_point_at(drag.origin) else {
                return;
            };
            self.emulator
                .start_selection(SelectionType::Simple, anchor, side);
            self.selection_drag = Some(SelectionDrag {
                armed: true,
                ..drag
            });
        }
        let Some((point, side)) = self.grid_point_at(event.position) else {
            return;
        };
        self.emulator.update_selection(point, side);
        cx.notify();
    }

    fn on_mouse_up(&mut self, event: &MouseUpEvent) {
        if event.button == MouseButton::Left {
            self.selection_drag = None;
        }
    }

    fn copy_selection(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(text) = self.emulator.selection_text() else {
            return false;
        };
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
        true
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let mods = &event.keystroke.modifiers;
        if event.keystroke.key == "c"
            && (mods.platform || (mods.control && mods.shift))
            && self.copy_selection(cx)
        {
            cx.stop_propagation();
            return;
        }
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
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.on_mouse_down(event, window, cx);
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                this.on_mouse_move(event, cx);
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, event: &MouseUpEvent, _, _| {
                    this.on_mouse_up(event);
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, event: &MouseUpEvent, _, _| {
                    this.on_mouse_up(event);
                }),
            )
            .on_action(cx.listener(|this, _: &crate::composer::Copy, _, cx| {
                this.copy_selection(cx);
            }))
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
            .flex()
            .flex_col()
            .children(self.stream_banner(cx))
            .child(
                div()
                    .flex_1()
                    .min_h(gpui::px(0.))
                    .child(TerminalElement::log(cx.entity(), focused)),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, Weak};

    use base64::Engine as _;
    use futures::StreamExt as _;
    use futures::channel::mpsc;
    use gpui::{Keystroke, Point, ScrollDelta, point, px, size};

    use super::*;
    use crate::state::AppState;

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

    fn open(cx: &mut gpui::TestAppContext) -> gpui::Entity<ProcessLogPane> {
        let state = cx.new(|_| AppState::new());
        cx.new(|cx| ProcessLogPane::new(state, "probe".into(), cx))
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
        let pane = open(cx);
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
        let pane = open(cx);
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
        let pane = open(cx);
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
        let state = cx.new(|_| AppState::new());
        let (view, visual) =
            cx.add_window_view(|_, cx| ProcessLogPane::new(state, "probe".into(), cx));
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

    #[derive(Default)]
    struct LogEngine {
        calls: Mutex<Vec<(String, serde_json::Value)>>,
        txs: Mutex<Vec<(mpsc::UnboundedSender<serde_json::Value>, Weak<()>)>>,
        reject: AtomicBool,
    }

    impl LogEngine {
        fn push(&self, event: TerminalEvent) {
            let value = serde_json::to_value(event).unwrap();
            let mut txs = self.txs.lock().expect("log txs");
            txs.retain(|(tx, _)| tx.unbounded_send(value.clone()).is_ok());
        }

        fn close(&self) {
            self.txs.lock().expect("log txs").clear();
        }

        fn recorded(&self) -> Vec<(String, serde_json::Value)> {
            self.calls.lock().expect("log calls").clone()
        }

        fn subscribers(&self) -> usize {
            self.txs
                .lock()
                .expect("log txs")
                .iter()
                .filter(|(_, token)| token.strong_count() > 0)
                .count()
        }
    }

    #[async_trait::async_trait]
    impl holt_rpc::RpcService for LogEngine {
        async fn handle(
            &self,
            method: &str,
            params: serde_json::Value,
        ) -> Result<holt_rpc::RpcReply, holt_rpc::RpcError> {
            self.calls
                .lock()
                .expect("log calls")
                .push((method.to_string(), params));
            if self.reject.load(Ordering::Relaxed) {
                return Err(holt_rpc::RpcError::Failed("process not found".into()));
            }
            if method != holt_rpc::methods::SUBSCRIBE_BACKGROUND_PROCESS {
                return Err(holt_rpc::RpcError::UnknownMethod(method.to_string()));
            }
            let (tx, rx) = mpsc::unbounded();
            let token = Arc::new(());
            self.txs
                .lock()
                .expect("log txs")
                .push((tx, Arc::downgrade(&token)));
            Ok(holt_rpc::RpcReply::Stream(
                rx.boxed()
                    .map(move |value| {
                        let _ = &token;
                        value
                    })
                    .boxed(),
            ))
        }
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
    }

    fn attach(
        state: &gpui::Entity<AppState>,
        engine: Arc<LogEngine>,
        runtime: &tokio::runtime::Runtime,
        cx: &mut gpui::TestAppContext,
    ) {
        let client = {
            let _guard = runtime.enter();
            holt_rpc::memory_client(engine)
        };
        state.update(cx, |state, cx| state.attach_test_engine(client, cx));
    }

    fn drive(runtime: &tokio::runtime::Runtime, mut park: impl FnMut()) {
        for _ in 0..32 {
            runtime.block_on(async { tokio::task::yield_now().await });
            park();
        }
    }

    fn data(seq: u64, text: &str) -> TerminalEvent {
        TerminalEvent::Data {
            seq,
            data: base64::engine::general_purpose::STANDARD.encode(text.as_bytes()),
        }
    }

    fn text_rows(pane: &ProcessLogPane) -> Vec<String> {
        (0..pane.rows())
            .map(|row| pane.row_text(row))
            .filter(|row| !row.is_empty())
            .collect()
    }

    #[gpui::test]
    fn replay_ends_complete_with_the_exit_line(cx: &mut gpui::TestAppContext) {
        let _locale = crate::i18n::tests::locale_lock();
        let runtime = runtime();
        let engine = Arc::new(LogEngine::default());
        let state = cx.new(|_| AppState::new());
        attach(&state, engine.clone(), &runtime, cx);
        let pane = cx.new(|cx| ProcessLogPane::new(state, "proc".into(), cx));
        drive(&runtime, || cx.run_until_parked());
        engine.push(data(1, "alpha\n"));
        engine.push(data(2, "beta\n"));
        engine.push(TerminalEvent::Exit {
            seq: 3,
            exit_code: 7,
            signal: None,
        });
        engine.close();
        drive(&runtime, || cx.run_until_parked());
        pane.update(cx, |pane, _| {
            assert_eq!(pane.stream_state(), StreamState::Complete);
            assert_eq!(pane.exited, Some(7));
            let rows = text_rows(pane);
            assert!(rows.iter().any(|row| row == "alpha"), "{rows:?}");
            assert!(rows.iter().any(|row| row == "beta"), "{rows:?}");
            let exited = t!("terminal_panel.notice.process_exited", code = 7).to_string();
            assert!(
                rows.iter().any(|row| row.contains(exited.as_str())),
                "{rows:?}"
            );
        });
    }

    #[gpui::test]
    fn an_early_close_interrupts_and_retry_resumes_after_the_last_seq(
        cx: &mut gpui::TestAppContext,
    ) {
        let _locale = crate::i18n::tests::locale_lock();
        cx.update(|cx| cx.set_global(crate::theme::Theme::default()));
        let runtime = runtime();
        let engine = Arc::new(LogEngine::default());
        let state = cx.new(|_| AppState::new());
        attach(&state, engine.clone(), &runtime, cx);
        let (view, visual) =
            cx.add_window_view(|_, cx| ProcessLogPane::new(state, "proc".into(), cx));
        drive(&runtime, || visual.run_until_parked());
        engine.push(data(4, "alpha\n"));
        drive(&runtime, || visual.run_until_parked());
        engine.close();
        drive(&runtime, || visual.run_until_parked());
        view.read_with(visual, |pane, _| {
            assert_eq!(pane.stream_state(), StreamState::Interrupted);
        });
        assert!(visual.debug_bounds("process-log-interrupted").is_some());
        let retry = visual
            .debug_bounds("process-log-retry")
            .expect("retry button");
        visual.simulate_click(retry.center(), Default::default());
        drive(&runtime, || visual.run_until_parked());
        let subs: Vec<_> = engine
            .recorded()
            .into_iter()
            .filter(|(method, _)| method == holt_rpc::methods::SUBSCRIBE_BACKGROUND_PROCESS)
            .collect();
        assert_eq!(subs.len(), 2, "{subs:?}");
        assert_eq!(subs[1].1["afterSeq"], 4);
        engine.push(data(5, "beta\n"));
        drive(&runtime, || visual.run_until_parked());
        view.read_with(visual, |pane, _| {
            let rows = text_rows(pane);
            assert_eq!(rows.iter().filter(|row| *row == "alpha").count(), 1);
            assert!(rows.iter().any(|row| row == "beta"), "{rows:?}");
        });
    }

    #[gpui::test]
    fn a_rejected_subscription_says_the_process_is_gone(cx: &mut gpui::TestAppContext) {
        let _locale = crate::i18n::tests::locale_lock();
        cx.update(|cx| cx.set_global(crate::theme::Theme::default()));
        let runtime = runtime();
        let engine = Arc::new(LogEngine::default());
        engine.reject.store(true, Ordering::Relaxed);
        let state = cx.new(|_| AppState::new());
        attach(&state, engine, &runtime, cx);
        let (view, visual) =
            cx.add_window_view(|_, cx| ProcessLogPane::new(state, "missing".into(), cx));
        drive(&runtime, || visual.run_until_parked());
        assert!(visual.debug_bounds("process-log-unavailable").is_some());
        assert!(visual.debug_bounds("process-log-retry").is_none());
        view.read_with(visual, |pane, _| {
            assert_eq!(pane.stream_state(), StreamState::Unavailable);
        });
    }

    #[gpui::test]
    fn a_leading_gap_marks_evicted_output(cx: &mut gpui::TestAppContext) {
        let _locale = crate::i18n::tests::locale_lock();
        let runtime = runtime();
        let engine = Arc::new(LogEngine::default());
        let state = cx.new(|_| AppState::new());
        attach(&state, engine.clone(), &runtime, cx);
        let pane = cx.new(|cx| ProcessLogPane::new(state, "proc".into(), cx));
        drive(&runtime, || cx.run_until_parked());
        engine.push(TerminalEvent::Gap { seq: 1 });
        engine.push(data(2, "after\n"));
        drive(&runtime, || cx.run_until_parked());
        pane.update(cx, |pane, _| {
            let marker = t!("terminal_panel.log_output_evicted").to_string();
            assert_eq!(pane.row_text(0), marker);
            assert!(text_rows(pane).iter().any(|row| row == "after"));
        });
    }

    #[gpui::test]
    fn a_mid_stream_gap_keeps_the_lines_already_shown(cx: &mut gpui::TestAppContext) {
        let _locale = crate::i18n::tests::locale_lock();
        let runtime = runtime();
        let engine = Arc::new(LogEngine::default());
        let state = cx.new(|_| AppState::new());
        attach(&state, engine.clone(), &runtime, cx);
        let pane = cx.new(|cx| ProcessLogPane::new(state, "proc".into(), cx));
        drive(&runtime, || cx.run_until_parked());
        engine.push(data(1, "alpha\n"));
        engine.push(TerminalEvent::Gap { seq: 2 });
        engine.push(data(3, "beta\n"));
        drive(&runtime, || cx.run_until_parked());
        pane.update(cx, |pane, _| {
            let rows = text_rows(pane);
            let marker = t!("terminal_panel.log_output_evicted").to_string();
            assert!(rows.iter().any(|row| row == "alpha"), "{rows:?}");
            assert!(rows.iter().any(|row| row == &marker), "{rows:?}");
            assert!(rows.iter().any(|row| row == "beta"), "{rows:?}");
        });
    }

    #[gpui::test]
    fn a_repeated_seq_is_applied_once(cx: &mut gpui::TestAppContext) {
        let runtime = runtime();
        let engine = Arc::new(LogEngine::default());
        let state = cx.new(|_| AppState::new());
        attach(&state, engine.clone(), &runtime, cx);
        let pane = cx.new(|cx| ProcessLogPane::new(state, "proc".into(), cx));
        drive(&runtime, || cx.run_until_parked());
        engine.push(data(1, "once\n"));
        engine.push(data(1, "twice\n"));
        drive(&runtime, || cx.run_until_parked());
        pane.update(cx, |pane, _| {
            let rows = text_rows(pane);
            assert!(rows.iter().any(|row| row == "once"), "{rows:?}");
            assert!(!rows.iter().any(|row| row == "twice"), "{rows:?}");
        });
    }

    #[gpui::test]
    fn filling_scrollback_sets_history_full_without_clearing(cx: &mut gpui::TestAppContext) {
        let pane = open(cx);
        pane.update(cx, |pane, cx| {
            pane.on_grid_metrics(geometry(40, 1), cx);
            for i in 0..super::SCROLLBACK_LINES {
                pane.push_output(format!("{i}\n").as_bytes(), cx);
            }
            pane.push_output(b"tail-marker", cx);
            assert!(pane.history_full());
            assert_eq!(pane.row_text(0), "tail-marker");
        });
    }

    #[gpui::test]
    fn keys_and_paste_send_no_terminal_write(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| cx.set_global(crate::theme::Theme::default()));
        let runtime = runtime();
        let engine = Arc::new(LogEngine::default());
        let state = cx.new(|_| AppState::new());
        attach(&state, engine.clone(), &runtime, cx);
        let (view, visual) =
            cx.add_window_view(|_, cx| ProcessLogPane::new(state, "proc".into(), cx));
        drive(&runtime, || visual.run_until_parked());
        view.update_in(&mut *visual, |pane, window, cx| {
            window.focus(&pane.focus_handle, cx);
        });
        visual.simulate_keystrokes("l enter");
        visual.simulate_input("pasted");
        drive(&runtime, || visual.run_until_parked());
        let calls = engine.recorded();
        let writes: Vec<_> = calls
            .iter()
            .filter(|(method, _)| method == holt_rpc::methods::WRITE_TERMINAL)
            .collect();
        assert!(writes.is_empty(), "{calls:?}");
        let subs = calls
            .iter()
            .filter(|(method, _)| method == holt_rpc::methods::SUBSCRIBE_BACKGROUND_PROCESS)
            .count();
        assert_eq!(subs, 1, "{calls:?}");
    }

    #[gpui::test]
    fn dropping_the_view_cancels_the_stream(cx: &mut gpui::TestAppContext) {
        let runtime = runtime();
        let engine = Arc::new(LogEngine::default());
        let state = cx.new(|_| AppState::new());
        attach(&state, engine.clone(), &runtime, cx);
        cx.update(|cx| cx.set_global(crate::theme::Theme::default()));
        let (view, visual) =
            cx.add_window_view(|_, cx| ProcessLogPane::new(state, "proc".into(), cx));
        drive(&runtime, || visual.run_until_parked());
        assert_eq!(engine.subscribers(), 1);
        drop(view);
        visual.update(|window, _| window.remove_window());
        drive(&runtime, || visual.run_until_parked());
        assert_eq!(engine.subscribers(), 0);
    }

    struct LogHost {
        pane: gpui::Entity<ProcessLogPane>,
        seen_c: std::rc::Rc<std::cell::Cell<bool>>,
        _observe: gpui::Subscription,
    }

    impl Render for LogHost {
        fn render(&mut self, _: &mut gpui::Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let seen = self.seen_c.clone();
            div()
                .size_full()
                .on_key_down(move |event: &KeyDownEvent, _, _| {
                    if event.keystroke.key == "c" {
                        seen.set(true);
                    }
                })
                .child(self.pane.clone())
        }
    }

    fn cell_center(geometry: GridGeometry, col: usize, row: usize) -> Point<Pixels> {
        point(
            geometry.origin.x + px(geometry.cell_w * (col as f32 + 0.25)),
            geometry.origin.y + px(geometry.line_h * (row as f32 + 0.5)),
        )
    }

    fn mount_log(
        cx: &mut gpui::TestAppContext,
    ) -> (
        gpui::Entity<ProcessLogPane>,
        &mut gpui::VisualTestContext,
        std::rc::Rc<std::cell::Cell<bool>>,
    ) {
        cx.update(|cx| cx.set_global(crate::theme::Theme::default()));
        let state = cx.new(|_| AppState::new());
        let pane = cx.new(|cx| ProcessLogPane::new(state, "probe".into(), cx));
        let seen = std::rc::Rc::new(std::cell::Cell::new(false));
        let pane_for_host = pane.clone();
        let seen_for_host = seen.clone();
        let (_host, visual) = cx.add_window_view(move |_, cx| {
            let _observe = cx.observe(&pane_for_host, |_, _, cx| cx.notify());
            LogHost {
                pane: pane_for_host,
                seen_c: seen_for_host,
                _observe,
            }
        });
        visual.simulate_resize(size(px(800.), px(600.)));
        visual.run_until_parked();
        pane.update(visual, |pane, cx| {
            pane.push_output(b"alpha\r\nbeta\r\n", cx);
        });
        visual.run_until_parked();
        (pane, visual, seen)
    }

    #[gpui::test]
    fn dragging_selects_a_word_and_a_short_move_does_not(cx: &mut gpui::TestAppContext) {
        {
            let (pane, visual, _) = mount_log(cx);
            let geometry = pane.read_with(visual, |pane, _| pane.geometry().unwrap());
            let start = cell_center(geometry, 0, 0);
            let end = cell_center(geometry, 5, 0);
            visual.simulate_mouse_down(start, gpui::MouseButton::Left, Default::default());
            visual.simulate_mouse_move(end, gpui::MouseButton::Left, Default::default());
            visual.simulate_mouse_up(end, gpui::MouseButton::Left, Default::default());
            pane.update(visual, |pane, cx| {
                assert_eq!(pane.selected_text().as_deref(), Some("alpha"));
                assert!(pane.copy_selection(cx));
            });
        }

        let (pane, visual, _) = mount_log(cx);
        let geometry = pane.read_with(visual, |pane, _| pane.geometry().unwrap());
        // Just left of the cell midpoint, so a one-pixel move crosses onto the
        // right half and would select the glyph if the drag threshold were gone.
        let start = point(
            geometry.origin.x + px(geometry.cell_w * 0.5 - 0.2),
            geometry.origin.y + px(geometry.line_h * 0.5),
        );
        visual.simulate_mouse_down(start, gpui::MouseButton::Left, Default::default());
        visual.simulate_mouse_move(
            point(start.x + px(1.), start.y),
            gpui::MouseButton::Left,
            Default::default(),
        );
        visual.simulate_mouse_up(start, gpui::MouseButton::Left, Default::default());
        pane.update(visual, |pane, cx| {
            assert!(!pane.emulator.has_selection());
            assert_eq!(pane.selected_text(), None);
            assert!(!pane.copy_selection(cx));
        });
    }

    #[gpui::test]
    fn double_click_selects_the_word_and_triple_click_selects_the_line(
        cx: &mut gpui::TestAppContext,
    ) {
        let (pane, visual, _) = mount_log(cx);
        let geometry = pane.read_with(visual, |pane, _| pane.geometry().unwrap());
        let beta = cell_center(geometry, 1, 1);
        visual.simulate_event(gpui::MouseDownEvent {
            position: beta,
            modifiers: Default::default(),
            button: gpui::MouseButton::Left,
            click_count: 2,
            first_mouse: false,
        });
        pane.read_with(visual, |pane, _| {
            assert_eq!(pane.selected_text().as_deref(), Some("beta"));
        });
        visual.simulate_event(gpui::MouseDownEvent {
            position: beta,
            modifiers: Default::default(),
            button: gpui::MouseButton::Left,
            click_count: 3,
            first_mouse: false,
        });
        pane.read_with(visual, |pane, _| {
            assert_eq!(pane.selected_text().as_deref(), Some("beta\n"));
        });
    }

    #[gpui::test]
    fn releasing_outside_ends_the_drag(cx: &mut gpui::TestAppContext) {
        let (pane, visual, _) = mount_log(cx);
        let geometry = pane.read_with(visual, |pane, _| pane.geometry().unwrap());
        let start = cell_center(geometry, 0, 0);
        let end = cell_center(geometry, 5, 0);
        let outside = point(px(-40.), px(-40.));
        visual.simulate_mouse_down(start, gpui::MouseButton::Left, Default::default());
        visual.simulate_mouse_move(end, gpui::MouseButton::Left, Default::default());
        visual.simulate_mouse_move(outside, gpui::MouseButton::Left, Default::default());
        visual.simulate_mouse_up(outside, gpui::MouseButton::Left, Default::default());
        let selected = pane.read_with(visual, |pane, _| pane.selected_text());
        visual.simulate_mouse_move(
            cell_center(geometry, 2, 1),
            gpui::MouseButton::Left,
            Default::default(),
        );
        pane.read_with(visual, |pane, _| {
            assert_eq!(pane.selected_text(), selected);
            assert!(pane.selection_drag.is_none());
        });
    }

    #[gpui::test]
    fn shift_click_extends_the_selection(cx: &mut gpui::TestAppContext) {
        let (pane, visual, _) = mount_log(cx);
        let geometry = pane.read_with(visual, |pane, _| pane.geometry().unwrap());
        let start = cell_center(geometry, 0, 0);
        let end = cell_center(geometry, 5, 0);
        visual.simulate_mouse_down(start, gpui::MouseButton::Left, Default::default());
        visual.simulate_mouse_move(end, gpui::MouseButton::Left, Default::default());
        visual.simulate_mouse_up(end, gpui::MouseButton::Left, Default::default());
        let shift = gpui::Modifiers {
            shift: true,
            ..Default::default()
        };
        visual.simulate_mouse_down(cell_center(geometry, 4, 1), gpui::MouseButton::Left, shift);
        pane.read_with(visual, |pane, _| {
            let text = pane.selected_text().unwrap();
            assert!(text.contains("alpha"), "{text}");
            assert!(text.contains("beta"), "{text}");
        });
    }

    #[gpui::test]
    fn copy_shortcut_is_consumed_only_when_text_is_selected(cx: &mut gpui::TestAppContext) {
        let (pane, visual, seen) = mount_log(cx);
        let geometry = pane.read_with(visual, |pane, _| pane.geometry().unwrap());
        let start = cell_center(geometry, 0, 0);
        let end = cell_center(geometry, 5, 0);
        visual.simulate_mouse_down(start, gpui::MouseButton::Left, Default::default());
        visual.simulate_mouse_move(end, gpui::MouseButton::Left, Default::default());
        visual.simulate_mouse_up(end, gpui::MouseButton::Left, Default::default());
        seen.set(false);
        visual.simulate_keystrokes("cmd-c");
        assert!(!seen.get(), "cmd-c with a selection is swallowed");
        visual.dispatch_action(crate::composer::Copy);
        pane.update(visual, |pane, cx| {
            assert!(pane.copy_selection(cx));
        });

        seen.set(false);
        pane.update(visual, |pane, cx| {
            pane.emulator.clear_selection();
            cx.notify();
        });
        visual.simulate_keystrokes("cmd-c");
        assert!(seen.get(), "cmd-c with no selection is not swallowed");
    }
}
