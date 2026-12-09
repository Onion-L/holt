//! A retained terminal viewport and its RPC session.
//!
//! Tabs are per selected chat and restored on return
//! (emulators — and their server-side PTYs — survive navigation; detach is not
//! close). Tab bar supports pointer drag-reorder with 150 ms sliding
//! transforms, middle-click close, and a "+" new-tab button; Cmd/Ctrl+J
//! toggles the panel (the shell owns the height animation + persistence).
//!
//! Data path per tab: `OpenTerminal` → `SubscribeTerminal` stream; Data frames
//! (base64) feed the [`Emulator`]; query responses write back; the stream
//! reconnects with exponential backoff resuming from `afterSeq`; Exit appends
//! the "[process exited N]" line and stops. Keyboard bytes coalesce for 12 ms
//! before `WriteTerminal`; viewport-driven resizes debounce 80 ms before
//! `ResizeTerminal` (the emulator resizes immediately).

use std::collections::HashMap;
use std::ops::Range;
use std::time::Duration;

use base64::Engine as _;
use gpui::{
    App, Context, Entity, FocusHandle, Focusable, IntoElement, KeyBinding, KeyDownEvent,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Render, ScrollDelta,
    SharedString, Subscription, Task, Window, div, prelude::*, px,
};

use holt_proto::{TerminalEvent, TerminalSession};
use holt_rpc::methods;

use crate::i18n::t;
use crate::motion::{self, AnimationExt as _, TAB_SLIDE};
use crate::settings::{TERMINAL_MAX_VH, TERMINAL_MIN_HEIGHT};
use crate::state::{AppState, EngineHandle};
use crate::theme::Theme;

use super::emulator::{CellSnapshot, CursorSnapshot, Emulator, GridPoint, SelectionType, Side};
use super::view::{
    COALESCE_MS, InputCoalescer, RESIZE_DEBOUNCE_MS, SELECTION_DRAG_THRESHOLD, TerminalElement,
    cell_at, keystroke_bytes, paste_bytes, terminal_panel_bg,
};

/// Fixed tab width — drag-reorder math stays analytic.
pub const TAB_WIDTH: f32 = 118.0;
pub const TAB_BAR_HEIGHT: f32 = 40.0;
const SELECTION_SCROLL_TICK_MS: u64 = 24;
const SCROLLBAR_TRACK_INSET: f32 = 4.0;
const SCROLLBAR_HIT_WIDTH: f32 = 10.0;
const SCROLLBAR_THUMB_WIDTH: f32 = 3.0;
const SCROLLBAR_HOVER_THUMB_WIDTH: f32 = 4.5;
const SCROLLBAR_MIN_THUMB: f32 = 24.0;

pub use super::panel::ToggleTerminal;

pub struct PaneFocused;
impl gpui::EventEmitter<PaneFocused> for TerminalPane {}

/// Bind the terminal keymap (global): Cmd+J on macOS, Ctrl+J elsewhere.
pub fn init(cx: &mut App) {
    let toggle = if cfg!(target_os = "macos") {
        "cmd-j"
    } else {
        "ctrl-j"
    };
    cx.bind_keys([KeyBinding::new(toggle, ToggleTerminal, None)]);
}

// ---------------------------------------------------------------------------
// Pure logic (unit-tested)
// ---------------------------------------------------------------------------

/// Panel height clamp: 160 px … 55 % of the viewport.
pub fn clamp_terminal_height(height: f32, viewport_h: f32) -> f32 {
    let max = (viewport_h * TERMINAL_MAX_VH).max(TERMINAL_MIN_HEIGHT);
    if height.is_finite() {
        height.clamp(TERMINAL_MIN_HEIGHT, max)
    } else {
        TERMINAL_MIN_HEIGHT
    }
}

/// Reconnect backoff: 500 ms doubling to an 8 s ceiling.
pub fn backoff_ms(attempt: u32) -> u64 {
    (500u64 << attempt.min(4)).min(8_000)
}

/// Move a tab from `from` to `to` (indices into the same vec).
pub fn reorder_tabs<T>(tabs: &mut Vec<T>, from: usize, to: usize) {
    if from >= tabs.len() || to >= tabs.len() || from == to {
        return;
    }
    let tab = tabs.remove(from);
    tabs.insert(to, tab);
}

/// Where a drag hovering at `rel_x` inside the tab strip would land.
pub fn drop_index(rel_x: f32, tab_w: f32, count: usize) -> usize {
    if count == 0 || tab_w <= 0.0 {
        return 0;
    }
    ((rel_x / tab_w).floor().max(0.0) as usize).min(count - 1)
}

/// Sliding transform (in tab-width units) for tab `ix` while `from` is dragged
/// over `over`: tabs between the two shift one slot toward the vacated gap.
pub fn slide_offset(ix: usize, from: usize, over: usize) -> f32 {
    if from < over && ix > from && ix <= over {
        -1.0
    } else if over < from && ix >= over && ix < from {
        1.0
    } else {
        0.0
    }
}

/// Active index after a reorder commit.
pub fn active_after_reorder(active: usize, from: usize, to: usize) -> usize {
    if active == from {
        to
    } else if from < active && to >= active {
        active - 1
    } else if from > active && to <= active {
        active + 1
    } else {
        active
    }
}

/// Active index after closing `closed` (given the new, shorter length).
pub fn active_after_close(active: usize, closed: usize, len_after: usize) -> usize {
    let shifted = if closed < active { active - 1 } else { active };
    if len_after == 0 {
        0
    } else {
        shifted.min(len_after - 1)
    }
}

/// The `[process exited N]` trailer, dimmed.
pub fn exit_message(code: i32) -> Vec<u8> {
    format!(
        "\r\n\x1b[90m{}\x1b[0m\r\n",
        t!("terminal_panel.notice.process_exited", code = code)
    )
    .into_bytes()
}

/// Tab title from the session's shell path ("/bin/zsh" → "zsh").
pub fn shell_title(shell: &str) -> String {
    let name = shell.rsplit(['/', '\\']).next().unwrap_or(shell).trim();
    if name.is_empty() {
        "terminal".to_string()
    } else {
        name.to_string()
    }
}

pub(super) fn decode_base64(data: &str) -> Vec<u8> {
    base64::engine::general_purpose::STANDARD
        .decode(data)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(data))
        .unwrap_or_else(|err| {
            tracing::warn!(error = %err, "terminal: dropping undecodable data frame");
            Vec::new()
        })
}

fn encode_base64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

// ---------------------------------------------------------------------------
// Entity
// ---------------------------------------------------------------------------

/// A grid snapshot handed to the paint element.
pub struct GridSnapshot {
    pub lines: Vec<Vec<CellSnapshot>>,
    pub cursor: Option<CursorSnapshot>,
}

/// Where the grid landed this frame, in window coordinates.
///
/// Reported by element prepaint because that is the only place the measured
/// font metrics exist. Mouse events arrive on the wrapping div in window
/// space, so mapping a pointer to a cell needs the glyph origin and the cell
/// size the *current* frame used — a stale one puts the selection a row off
/// after a resize.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GridGeometry {
    /// Full terminal body bounds, used by edge scrolling and the scrollbar.
    pub bounds: gpui::Bounds<Pixels>,
    /// Top-left of the first glyph (bounds origin plus padding).
    pub origin: gpui::Point<Pixels>,
    pub cell_w: f32,
    pub line_h: f32,
    pub cols: u16,
    pub rows: u16,
}

/// An in-flight left-button gesture.
///
/// A press alone does not select. It arms this, and only pointer travel past
/// [`SELECTION_DRAG_THRESHOLD`] promotes it to a real selection — otherwise the
/// click that focuses the panel would leave a one-cell selection behind
/// whenever the hand moves a pixel.
#[derive(Debug, Clone, Copy)]
pub(super) struct SelectionDrag {
    /// Press position, in window space: both the threshold origin and the
    /// selection's anchor, so the selection starts where the press landed
    /// rather than where the threshold happened to trip.
    pub(super) origin: gpui::Point<Pixels>,
    /// Latest pointer sample. Edge scrolling keeps using it while the pointer
    /// is stationary, updating the selection after every scrollback step.
    pub(super) position: gpui::Point<Pixels>,
    pub(super) armed: bool,
}

#[derive(Debug, Clone, Copy)]
struct ScrollbarDrag {
    grab_offset: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct ScrollbarMetrics {
    track_top: f32,
    track_height: f32,
    thumb_top: f32,
    thumb_height: f32,
    history_lines: usize,
}

impl ScrollbarMetrics {
    fn travel(self) -> f32 {
        (self.track_height - self.thumb_height).max(0.0)
    }
}

fn scrollbar_metrics(
    bounds: gpui::Bounds<Pixels>,
    rows: usize,
    history_lines: usize,
    display_offset: usize,
) -> Option<ScrollbarMetrics> {
    if history_lines == 0 {
        return None;
    }
    let track_height = (f32::from(bounds.size.height) - SCROLLBAR_TRACK_INSET * 2.0).max(0.0);
    if track_height <= 0.0 {
        return None;
    }
    let total_lines = history_lines.saturating_add(rows).max(1);
    let thumb_height = (track_height * rows as f32 / total_lines as f32)
        .max(SCROLLBAR_MIN_THUMB)
        .min(track_height);
    let travel = (track_height - thumb_height).max(0.0);
    let offset = display_offset.min(history_lines);
    let progress_from_top = 1.0 - offset as f32 / history_lines as f32;
    Some(ScrollbarMetrics {
        track_top: f32::from(bounds.top()) + SCROLLBAR_TRACK_INSET,
        track_height,
        thumb_top: travel * progress_from_top,
        thumb_height,
        history_lines,
    })
}

/// Terminal scroll direction for a selection near the grid edge.
///
/// Alacritty uses positive deltas for history (up) and negative deltas for the
/// live bottom. Speed is line-based because the terminal cannot expose partial
/// rows without breaking its fixed grid.
fn selection_scroll_lines(geometry: GridGeometry, position: gpui::Point<Pixels>) -> i32 {
    let grid_height = geometry.line_h * geometry.rows as f32;
    if grid_height <= 0.0 {
        return 0;
    }
    let edge = geometry.line_h.min(grid_height / 3.0);
    let y = f32::from(position.y);
    let top = f32::from(geometry.origin.y);
    let bottom = top + grid_height;
    let speed = |penetration: f32| {
        let t = (penetration / edge).clamp(0.0, 1.0);
        (1.0 + 2.0 * t * t).round() as i32
    };
    if y < top + edge {
        speed(top + edge - y)
    } else if y > bottom - edge {
        -speed(y - (bottom - edge))
    } else {
        0
    }
}

struct TerminalTab {
    key: u64,
    title: SharedString,
    terminal_id: Option<String>,
    emulator: Emulator,
    exited: Option<i32>,
    last_seq: u64,
    coalescer: InputCoalescer,
    flush_task: Option<Task<()>>,
    write_task: Option<Task<()>>,
    resize_task: Option<Task<()>>,
    /// Open + subscribe/reconnect lifecycle; dropping it cancels the stream.
    _run: Option<Task<()>>,
}

#[derive(Default)]
struct ChatTabs {
    tabs: Vec<TerminalTab>,
    active: usize,
}

/// Drag-reorder state; `epoch` keys the 150 ms slide animation restarts.
struct DragState {
    from: usize,
    over: usize,
    epoch: usize,
    prev_over: usize,
}

/// The dragged-tab payload (gpui drag-and-drop).
struct TabDragPayload {
    chat: String,
    from: usize,
    title: SharedString,
}

struct TabGhost {
    title: SharedString,
}

impl Render for TabGhost {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx);
        div()
            .w(px(TAB_WIDTH))
            .h(px(28.0))
            .px(px(Theme::SPACE_SM))
            .flex()
            .items_center()
            .rounded(px(Theme::CONTROL_RADIUS))
            .bg(theme.surface_raised)
            .border_1()
            .border_color(theme.border_strong)
            .text_size(crate::typography::ui_rems(12.0))
            .text_color(theme.text)
            .opacity(0.85)
            .child(div().truncate().child(self.title.clone()))
    }
}

pub struct TerminalPane {
    state: Entity<AppState>,
    chat_id: String,
    marked: String,
    marked_selection: Range<usize>,
    search: Entity<crate::composer::ComposerInput>,
    search_open: bool,
    search_match: bool,
    search_sub: Option<Subscription>,
    mouse_cell: Option<(usize, usize)>,
    /// Whether this pane reported the current left press to its PTY. Only
    /// that gesture may report an outside release and consume the event.
    reported_left_mouse_down: bool,
    focus_subs: Vec<Subscription>,
    stream_notice: Option<String>,
    focus_handle: FocusHandle,
    chats: HashMap<String, ChatTabs>,
    /// Shell-driven visibility gate: no RPC happens while closed (lazy).
    open: bool,
    /// Right-pane surface host mode: the SHELL owns the tab strip (surface
    /// tabs), so the internal bar hides, tabs are only ever created
    /// explicitly (no ensure-on-open/chat-switch), and closing the last tab
    /// must not dispatch the bottom drawer's [`ToggleTerminal`].
    embedded: bool,
    /// The right pane is in its width tween. Keep painting the retained grid
    /// through the changing clip, but do not feed transient widths into the
    /// emulator: alternate-screen rows truncate rather than reflow.
    resize_suspended: bool,
    tab_seq: u64,
    drag: Option<DragState>,
    last_selected: Option<String>,
    /// Last reported grid placement; `None` until the first prepaint.
    geometry: Option<GridGeometry>,
    /// Left-button gesture in flight, if any.
    selection_drag: Option<SelectionDrag>,
    /// One-shot timer rescheduled only while a live selection remains in an
    /// edge zone.
    selection_scroll_task: Option<Task<()>>,
    /// Active scrollbar thumb/track drag.
    scrollbar_drag: Option<ScrollbarDrag>,
    /// The terminal owns the cursor. The scrollbar is an on-demand affordance
    /// rather than a permanently painted rail beside the panel.
    terminal_hovered: bool,
    scrollbar_hovered: bool,
    _observe: Subscription,
}

impl TerminalPane {
    pub fn new(state: Entity<AppState>, chat_id: String, cx: &mut Context<Self>) -> Self {
        let observe = cx.observe(&state, |this: &mut Self, _, cx| this.on_state_changed(cx));
        Self {
            state,
            chat_id,
            marked: String::new(),
            marked_selection: 0..0,
            search: cx.new(|cx| {
                crate::composer::ComposerInput::new(t!("terminal_panel.search.placeholder"), cx)
            }),
            search_open: false,
            search_match: true,
            search_sub: None,
            mouse_cell: None,
            reported_left_mouse_down: false,
            focus_subs: Vec::new(),
            stream_notice: None,
            focus_handle: cx.focus_handle(),
            chats: HashMap::new(),
            open: false,
            embedded: true,
            resize_suspended: false,
            tab_seq: 0,
            drag: None,
            last_selected: None,
            geometry: None,
            selection_drag: None,
            selection_scroll_task: None,
            scrollbar_drag: None,
            terminal_hovered: false,
            scrollbar_hovered: false,
            _observe: observe,
        }
    }

    /// A panel in right-pane surface-host mode (see the `embedded` field).
    pub fn new_embedded(state: Entity<AppState>, chat_id: String, cx: &mut Context<Self>) -> Self {
        let mut panel = Self::new(state, chat_id, cx);
        panel.search_sub = Some(
            cx.subscribe(&panel.search, |this, _, event, cx| match event {
                crate::composer::ComposerInputEvent::Edited => this.find(false, true, cx),
                crate::composer::ComposerInputEvent::Submitted => this.find(false, false, cx),
                _ => {}
            }),
        );
        panel.ensure_tab(cx);
        panel
    }

    pub fn focus_handle(&self) -> FocusHandle {
        self.focus_handle.clone()
    }

    pub fn running(&self, cx: &App) -> bool {
        self.active_tab(cx).is_some_and(|t| t.exited.is_none())
    }
    pub fn terminal_id(&self, cx: &App) -> Option<String> {
        self.active_tab(cx).and_then(|tab| tab.terminal_id.clone())
    }
    /// The live OSC 0/2 title when the running program set one (shells title
    /// themselves with the cwd / running command — the contextual name, user
    /// request); `None` leaves the display name to the owning surface.
    pub fn osc_title(&self, cx: &App) -> Option<SharedString> {
        self.active_tab(cx).and_then(|tab| {
            tab.emulator
                .title()
                .map(str::trim)
                .filter(|title| !title.is_empty())
                .map(|title| title.to_string().into())
        })
    }
    pub fn close_session(&mut self, cx: &mut Context<Self>) {
        let engine = self.engine(cx);
        for (_, tabs) in self.chats.drain() {
            for mut tab in tabs.tabs {
                if let Some(run) = tab._run.take() {
                    run.detach();
                }
                if let (Some(engine), Some(id)) = (engine.clone(), tab.terminal_id) {
                    cx.spawn(async move |_, _| {
                        let _ = engine
                            .client()
                            .call(
                                methods::CLOSE_TERMINAL,
                                serde_json::json!({"terminalId": id}),
                            )
                            .await;
                    })
                    .detach();
                }
            }
        }
    }
    fn restart(&mut self, cx: &mut Context<Self>) {
        self.close_session(cx);
        self.stream_notice = None;
        self.open_tab(self.chat_id.clone(), cx);
    }
    pub fn open_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_open = true;
        window.focus(&self.search.focus_handle(cx), cx);
        cx.notify();
    }
    fn find(&mut self, backwards: bool, reset: bool, cx: &mut Context<Self>) {
        let query = self.search.read(cx).text().to_owned();
        self.search_match = self
            .with_active_emulator(cx, |e| e.find(&query, backwards, reset))
            .unwrap_or(false);
        cx.notify();
    }
    fn report_focus(&mut self, focused: bool, cx: &mut Context<Self>) {
        if focused {
            cx.emit(PaneFocused);
        }
        if self
            .active_tab(cx)
            .is_some_and(|t| t.emulator.focus_reporting())
        {
            self.queue_input(if focused { b"\x1b[I" } else { b"\x1b[O" }, cx);
        }
        cx.notify();
    }
    pub fn composition(&self) -> &str {
        &self.marked
    }

    fn report_mouse(
        &mut self,
        position: gpui::Point<Pixels>,
        button: Option<MouseButton>,
        released: bool,
        motion: bool,
        mods: gpui::Modifiers,
        cx: &mut Context<Self>,
    ) -> bool {
        if mods.shift || mods.platform {
            return false;
        }
        let Some(g) = self.geometry else {
            return false;
        };
        let hit = cell_at(
            f32::from(position.x - g.origin.x),
            f32::from(position.y - g.origin.y),
            g.cell_w,
            g.line_h,
            g.cols as usize,
            g.rows as usize,
        );
        let code = match button {
            Some(MouseButton::Left) => 0,
            Some(MouseButton::Middle) => 1,
            Some(MouseButton::Right) => 2,
            _ => 3,
        };
        let bytes = self.active_tab(cx).and_then(|t| {
            t.emulator.mouse_bytes(
                code,
                released,
                motion,
                hit.row,
                hit.col,
                (mods.alt as u8) * 8 + (mods.control as u8) * 16,
            )
        });
        let Some(bytes) = bytes else {
            return false;
        };
        if !motion || self.mouse_cell != Some((hit.row, hit.col)) {
            self.queue_input(&bytes, cx);
        }
        self.mouse_cell = Some((hit.row, hit.col));
        cx.stop_propagation();
        true
    }

    pub fn set_resize_suspended(&mut self, suspended: bool) {
        self.resize_suspended = suspended;
    }

    /// Shell toggle hook. Opening lazily creates the first tab for the
    /// selected chat (drawer mode; embedded tabs are explicit); closing
    /// keeps every session alive (detach ≠ close).
    pub fn set_open(&mut self, open: bool, cx: &mut Context<Self>) {
        self.open = open;
        if open && !self.embedded {
            self.ensure_tab(cx);
        }
        cx.notify();
    }

    /// A tab's display label: the live OSC 0/2 title when the running
    /// program set one (shells title themselves with the cwd / running
    /// command — the contextual name, user request), else the fixed
    /// "Terminal N".
    fn display_title(tab: &TerminalTab) -> SharedString {
        match tab.emulator.title().map(str::trim) {
            Some(title) if !title.is_empty() => title.to_string().into(),
            _ => tab.title.clone(),
        }
    }

    // ---- embedded (right-pane surface) API — the shell's tab strip drives
    // ---- these; keys are stable across reorders/closes.

    /// `(key, title, exited)` for the selected chat's tabs, in tab order.
    pub fn tab_summaries(&self, cx: &App) -> Vec<(u64, SharedString, bool)> {
        let Some(chat) = self.selected_chat(cx) else {
            return Vec::new();
        };
        self.chats
            .get(&chat)
            .map(|tabs| {
                tabs.tabs
                    .iter()
                    .map(|t| (t.key, Self::display_title(t), t.exited.is_some()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Open a fresh tab for the selected chat and return its key.
    pub fn open_tab_for_selected(&mut self, cx: &mut Context<Self>) -> Option<u64> {
        let chat = self.selected_chat(cx)?;
        self.open_tab(chat, cx);
        Some(self.tab_seq)
    }

    /// Make `key` the rendered tab of the selected chat.
    pub fn select_tab_by_key(&mut self, key: u64, cx: &mut Context<Self>) {
        let Some(chat) = self.selected_chat(cx) else {
            return;
        };
        let Some(ix) = self
            .chats
            .get(&chat)
            .and_then(|tabs| tabs.tabs.iter().position(|t| t.key == key))
        else {
            return;
        };
        self.select_tab(&chat, ix, cx);
    }

    /// Close the selected chat's tab `key` (surface-tab ✕).
    pub fn close_tab_by_key(&mut self, key: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(chat) = self.selected_chat(cx) else {
            return;
        };
        self.close_tab(&chat, key, window, cx);
    }

    fn on_state_changed(&mut self, cx: &mut Context<Self>) {
        let selected = self.state.read(cx).selected_chat.clone();
        let switched = selected != self.last_selected;
        if switched {
            self.last_selected = selected;
            self.drag = None;
        }
        if self.open && !self.embedded {
            // Returning to a chat with tabs restores them; a fresh chat (or an
            // engine that only just finished booting) gets its first tab —
            // ensure_tab is idempotent, so calling on every state change is safe.
            // Embedded: surface tabs are explicit — a chat switch just shows
            // that chat's own tabs (or the shell's surface picker).
            self.ensure_tab(cx);
        }
        if switched {
            cx.notify();
        }
    }

    fn engine(&self, cx: &App) -> Option<EngineHandle> {
        self.state.read(cx).engine().cloned()
    }

    fn selected_chat(&self, cx: &App) -> Option<String> {
        let _ = cx;
        Some(self.chat_id.clone())
    }

    fn ensure_tab(&mut self, cx: &mut Context<Self>) {
        let Some(chat) = self.selected_chat(cx) else {
            return;
        };
        if self.chats.get(&chat).is_none_or(|c| c.tabs.is_empty()) {
            self.open_tab(chat, cx);
        }
    }

    fn tab_mut(&mut self, chat: &str, key: u64) -> Option<&mut TerminalTab> {
        self.chats
            .get_mut(chat)?
            .tabs
            .iter_mut()
            .find(|t| t.key == key)
    }

    fn active_tab(&self, cx: &App) -> Option<&TerminalTab> {
        let chat = self.selected_chat(cx)?;
        let tabs = self.chats.get(&chat)?;
        tabs.tabs.get(tabs.active)
    }

    // ---- open / stream lifecycle ----

    fn open_tab(&mut self, chat: String, cx: &mut Context<Self>) {
        let Some(engine) = self.engine(cx) else {
            return;
        };
        self.tab_seq += 1;
        let key = self.tab_seq;
        let entry = self.chats.entry(chat.clone()).or_default();
        let tab_no = entry.tabs.len() + 1;
        entry.tabs.push(TerminalTab {
            key,
            title: t!("terminal_panel.tab_title", no = tab_no).into(),
            terminal_id: None,
            emulator: Emulator::new(80, 24),
            exited: None,
            last_seq: 0,
            coalescer: InputCoalescer::default(),
            flush_task: None,
            write_task: None,
            resize_task: None,
            _run: None,
        });
        entry.active = entry.tabs.len() - 1;

        // Chat-less canvas terminals carry their root explicitly: the
        // selected Space's path, or nothing in the no-project empty state
        // (the engine then falls back to the user's home directory).
        let cwd = if crate::terminal::panel::is_canvas_terminal_key(&chat) {
            self.state
                .read(cx)
                .selected_space_row()
                .map(|space| space.path.clone())
        } else {
            None
        };
        let run = Self::spawn_session(chat.clone(), key, cwd, engine, cx);
        if let Some(tab) = self.tab_mut(&chat, key) {
            tab._run = Some(run);
        }
        cx.notify();
    }

    /// OpenTerminal, then pump SubscribeTerminal with reconnect backoff.
    fn spawn_session(
        chat: String,
        key: u64,
        cwd: Option<String>,
        engine: EngineHandle,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        cx.spawn(async move |this, cx| {
            let (cols, rows) = this
                .update(cx, |panel, _| {
                    panel
                        .tab_mut(&chat, key)
                        .map(|t| (t.emulator.cols() as u16, t.emulator.rows() as u16))
                        .unwrap_or((80, 24))
                })
                .unwrap_or((80, 24));

            let opened = engine
                .client()
                .call_as::<TerminalSession>(
                    methods::OPEN_TERMINAL,
                    serde_json::json!({ "chatId": chat, "cols": cols, "rows": rows, "cwd": cwd }),
                )
                .await;
            let session = match opened {
                Ok(session) => session,
                Err(err) => {
                    tracing::warn!(error = %err, "OpenTerminal failed");
                    let _ = this.update(cx, |panel, cx| {
                        if let Some(tab) = panel.tab_mut(&chat, key) {
                            tab.emulator.feed(
                                format!(
                                    "\x1b[31m{}\x1b[0m\r\n",
                                    t!("terminal_panel.notice.open_failed", error = err)
                                )
                                .as_bytes(),
                            );
                            tab.exited = Some(-1);
                            cx.notify();
                        }
                    });
                    return;
                }
            };
            let terminal_id = session.id.clone();
            let attached = this
                .update(cx, |panel, cx| {
                    if let Some(tab) = panel.tab_mut(&chat, key) {
                        tab.terminal_id = Some(terminal_id.clone());
                        cx.notify();
                        Some((tab.emulator.cols(), tab.emulator.rows()))
                    } else {
                        None
                    }
                })
                .unwrap_or(None);
            let Some((cols, rows)) = attached else {
                // Tab was closed before the open completed — release the PTY.
                let _ = engine
                    .client()
                    .call(
                        methods::CLOSE_TERMINAL,
                        serde_json::json!({ "terminalId": terminal_id }),
                    )
                    .await;
                return;
            };
            // The first layout may finish while OpenTerminal is still pending.
            // Apply its current size even if the debounced resize already ran.
            let _ = engine.client().call(
                methods::RESIZE_TERMINAL,
                serde_json::json!({ "terminalId": terminal_id, "cols": cols, "rows": rows }),
            ).await;

            let mut attempt: u32 = 0;
            let mut frame_bytes = 0usize;
            loop {
                let Ok(after_seq) = this.update(cx, |panel, _| {
                    panel.tab_mut(&chat, key).map(|t| t.last_seq)
                }) else {
                    return; // entity released
                };
                let Some(after_seq) = after_seq else { return }; // tab closed

                let subscribed = engine
                    .client()
                    .subscribe(
                        methods::SUBSCRIBE_TERMINAL,
                        serde_json::json!({ "terminalId": terminal_id, "afterSeq": after_seq }),
                    )
                    .await;
                let mut rx = match subscribed {
                    Ok(rx) => rx,
                    Err(err) => {
                        tracing::debug!(error = %err, attempt, "SubscribeTerminal failed; backing off");
                        cx.background_executor()
                            .timer(Duration::from_millis(backoff_ms(attempt)))
                            .await;
                        attempt = attempt.saturating_add(1);
                        continue;
                    }
                };

                while let Some(value) = rx.recv().await {
                    let event: TerminalEvent = match serde_json::from_value(value) {
                        Ok(event) => event,
                        Err(err) => {
                            tracing::warn!(error = %err, "terminal: malformed stream frame");
                            continue;
                        }
                    };
                    attempt = 0;
                    if let TerminalEvent::Data { data, .. } = &event { frame_bytes += data.len(); }
                    let outcome = this.update(cx, |panel, cx| {
                        panel.apply_stream_event(&chat, key, &engine, event, cx)
                    });
                    match outcome {
                        Ok(StreamDisposition::Continue) => {}
                        Ok(StreamDisposition::Stop) => return,
                        Err(_) => return,
                    }
                    if frame_bytes >= 64 * 1024 {
                        frame_bytes = 0;
                        cx.background_executor().timer(Duration::from_millis(1)).await;
                    }
                }

                // Stream dropped without an exit — reconnect from afterSeq.
                let done = this
                    .update(cx, |panel, _| {
                        panel.tab_mut(&chat, key).map(|t| t.exited.is_some()).unwrap_or(true)
                    })
                    .unwrap_or(true);
                if done {
                    return;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(backoff_ms(attempt)))
                    .await;
                attempt = attempt.saturating_add(1);
            }
        })
    }

    fn apply_stream_event(
        &mut self,
        chat: &str,
        key: u64,
        engine: &EngineHandle,
        event: TerminalEvent,
        cx: &mut Context<Self>,
    ) -> StreamDisposition {
        let Some(tab) = self.tab_mut(chat, key) else {
            return StreamDisposition::Stop;
        };
        match event {
            TerminalEvent::Gap { seq } => {
                self.stream_notice = Some(t!("terminal_panel.notice.output_lost").into());
                let Some(tab) = self.tab_mut(chat, key) else {
                    return StreamDisposition::Stop;
                };
                tab.last_seq = seq;
                tab.emulator =
                    Emulator::new(tab.emulator.cols() as u16, tab.emulator.rows() as u16);
                tab.emulator
                    .feed(format!("[{}]\r\n", t!("terminal_panel.notice.output_lost")).as_bytes());
                cx.notify();
                StreamDisposition::Continue
            }
            TerminalEvent::Data { seq, data } => {
                if seq <= tab.last_seq {
                    return StreamDisposition::Continue;
                }
                tab.last_seq = seq;
                let responses = tab.emulator.feed(&decode_base64(&data));
                if !responses.is_empty()
                    && let Some(id) = tab.terminal_id.clone()
                {
                    // Query responses (DSR etc.) go straight back, no coalescing.
                    let engine = engine.clone();
                    let data = encode_base64(&responses);
                    cx.spawn(async move |_, _| {
                        let _ = engine
                            .client()
                            .call(
                                methods::WRITE_TERMINAL,
                                serde_json::json!({ "terminalId": id, "data": data }),
                            )
                            .await;
                    })
                    .detach();
                }
                cx.notify();
                StreamDisposition::Continue
            }
            TerminalEvent::Exit { seq, exit_code, .. } => {
                tab.last_seq = seq;
                tab.exited = Some(exit_code);
                tab.emulator.feed(&exit_message(exit_code));
                cx.notify();
                StreamDisposition::Stop
            }
        }
    }

    // ---- input ----

    /// Queue keyboard bytes on the active tab (12 ms coalescing window).
    fn queue_input(&mut self, bytes: &[u8], cx: &mut Context<Self>) {
        if bytes.is_empty() {
            return;
        }
        let Some(chat) = self.selected_chat(cx) else {
            return;
        };
        let Some(tabs) = self.chats.get_mut(&chat) else {
            return;
        };
        let active = tabs.active;
        let Some(tab) = tabs.tabs.get_mut(active) else {
            return;
        };
        if tab.exited.is_some() {
            return;
        }
        // A keypress while scrolled back snaps to the live bottom (xterm).
        if tab.emulator.display_offset() > 0 {
            tab.emulator.scroll_to_bottom();
        }
        let key = tab.key;
        if tab.coalescer.push(bytes) {
            tab.flush_task = Some(Self::schedule_flush(chat, key, cx));
        }
    }

    fn schedule_flush(chat: String, key: u64, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(COALESCE_MS))
                .await;
            let _ = this.update(cx, |panel, cx| panel.flush_input(chat, key, cx));
        })
    }

    fn flush_input(&mut self, chat: String, key: u64, cx: &mut Context<Self>) {
        let Some(engine) = self.engine(cx) else {
            return;
        };
        let Some(tab) = self.tab_mut(&chat, key) else {
            return;
        };
        if tab.coalescer.is_empty() {
            return;
        }
        let Some(id) = tab.terminal_id.clone() else {
            // OpenTerminal still in flight — keep the buffer, retry shortly.
            if tab.exited.is_none() {
                tab.flush_task = Some(Self::schedule_flush(chat, key, cx));
            }
            return;
        };
        let bytes = tab.coalescer.take();
        let previous = tab.write_task.take();
        tab.write_task = Some(cx.spawn(async move |this, cx| {
            if let Some(previous) = previous {
                previous.await;
            }
            for chunk in bytes.chunks(64 * 1024) {
                if let Err(error) = engine
                    .client()
                    .call(
                        methods::WRITE_TERMINAL,
                        serde_json::json!({ "terminalId": id, "data": encode_base64(chunk) }),
                    )
                    .await
                {
                    let _ = this.update(cx, |pane, cx| {
                        pane.stream_notice =
                            Some(t!("terminal_panel.notice.input_failed", error = error).into());
                        cx.notify();
                    });
                    break;
                }
            }
        }));
    }

    fn paste_clipboard(&mut self, cx: &mut Context<Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        let bracketed = self
            .active_tab(cx)
            .map(|tab| tab.emulator.bracketed_paste_mode())
            .unwrap_or(false);
        let bytes = paste_bytes(&text, bracketed);
        self.queue_input(&bytes, cx);
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let ks = &event.keystroke;
        let mods = &ks.modifiers;
        if !self.marked.is_empty() && !mods.platform {
            return;
        }
        // Paste: Cmd+V (macOS) / Ctrl+Shift+V.
        if ks.key == "v" && (mods.platform || (mods.control && mods.shift)) {
            self.paste_clipboard(cx);
            cx.stop_propagation();
            return;
        }
        // Copy: Cmd+C (macOS) / Ctrl+Shift+C. Only swallowed when it actually
        // copied — so Ctrl+Shift+C with nothing selected still falls through
        // to the interrupt, and plain Ctrl+C (no shift) never reaches here.
        if ks.key == "c"
            && (mods.platform || (mods.control && mods.shift))
            && self.copy_selection(cx)
        {
            cx.stop_propagation();
            return;
        }
        let app_cursor = self
            .active_tab(cx)
            .map(|tab| tab.emulator.app_cursor_mode())
            .unwrap_or(false);
        // macOS also sets key_char for Enter and Tab. Only printable text
        // belongs to the text input handler; control keys need PTY encoding.
        if !mods.control
            && !mods.alt
            && !mods.platform
            && (ks
                .key_char
                .as_deref()
                .is_some_and(|text| !text.is_empty() && text.chars().all(|ch| !ch.is_control()))
                || ks.key.chars().count() == 1
                || ks.key == "space")
        {
            return;
        }
        if let Some(bytes) = keystroke_bytes(&ks.key, ks.key_char.as_deref(), mods, app_cursor) {
            self.queue_input(&bytes, cx);
            cx.stop_propagation();
        }
    }

    // ---- grid metrics / element hooks ----

    /// Called from element prepaint with the frame's grid placement. Resizes
    /// the emulator immediately; the `ResizeTerminal` RPC debounces 80 ms.
    pub fn on_grid_metrics(&mut self, geometry: GridGeometry, cx: &mut Context<Self>) {
        // Stash unconditionally, before the early returns below: pointer
        // mapping needs the placement even on frames where nothing resized,
        // which is almost all of them.
        self.geometry = Some(geometry);
        if self.resize_suspended {
            return;
        }
        let (cols, rows) = (geometry.cols, geometry.rows);
        let Some(chat) = self.selected_chat(cx) else {
            return;
        };
        let Some(tabs) = self.chats.get_mut(&chat) else {
            return;
        };
        let active = tabs.active;
        let Some(tab) = tabs.tabs.get_mut(active) else {
            return;
        };
        if tab.emulator.cols() == cols as usize && tab.emulator.rows() == rows as usize {
            return;
        }
        tab.emulator.resize(cols, rows);
        let key = tab.key;
        let engine = self.engine(cx);
        if let (Some(engine), Some(tab)) = (engine, self.tab_mut(&chat, key)) {
            let id = tab.terminal_id.clone();
            tab.resize_task = Some(cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(RESIZE_DEBOUNCE_MS))
                    .await;
                // Re-read the *current* size — later prepaints may have
                // resized again inside the debounce window.
                let Ok(current) = this.update(cx, |panel, _| {
                    panel
                        .tab_mut(&chat, key)
                        .map(|t| (t.terminal_id.clone(), t.emulator.cols(), t.emulator.rows()))
                }) else {
                    return;
                };
                let Some((stored_id, cols, rows)) = current else {
                    return;
                };
                let Some(id) = stored_id.or(id) else { return };
                let _ = engine
                    .client()
                    .call(
                        methods::RESIZE_TERMINAL,
                        serde_json::json!({ "terminalId": id, "cols": cols, "rows": rows }),
                    )
                    .await;
            }));
        }
        // Deliberately no cx.notify(): this runs during prepaint of the
        // current frame, which already paints the resized grid.
    }

    /// Snapshot for the paint element.
    pub fn active_grid_snapshot(&self, cx: &App) -> Option<GridSnapshot> {
        let tab = self.active_tab(cx)?;
        Some(GridSnapshot {
            lines: tab.emulator.lines(),
            cursor: tab.emulator.cursor(),
        })
    }

    // ---- selection ----

    /// Run `f` against the active tab's emulator.
    fn with_active_emulator<R>(
        &mut self,
        cx: &App,
        f: impl FnOnce(&mut Emulator) -> R,
    ) -> Option<R> {
        let chat = self.selected_chat(cx)?;
        let tabs = self.chats.get_mut(&chat)?;
        let active = tabs.active;
        tabs.tabs.get_mut(active).map(|tab| f(&mut tab.emulator))
    }

    /// Window position → grid point, using this frame's placement. `None`
    /// before the first prepaint, or when no tab is active.
    fn grid_point_at(
        &mut self,
        position: gpui::Point<Pixels>,
        cx: &App,
    ) -> Option<(GridPoint, Side)> {
        let geometry = self.geometry?;
        let hit = cell_at(
            f32::from(position.x - geometry.origin.x),
            f32::from(position.y - geometry.origin.y),
            geometry.cell_w,
            geometry.line_h,
            geometry.cols as usize,
            geometry.rows as usize,
        );
        let point = self.with_active_emulator(cx, |emu| emu.grid_point(hit.row, hit.col))?;
        Some((point, hit.side))
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        let reported = self.report_mouse(
            event.position,
            Some(event.button),
            false,
            false,
            event.modifiers,
            cx,
        );
        if event.button == MouseButton::Left {
            self.reported_left_mouse_down = reported;
        }
        if reported {
            return;
        }
        let Some((point, side)) = self.grid_point_at(event.position, cx) else {
            return;
        };
        if event.modifiers.platform
            && let Some(url) = self.with_active_emulator(cx, |e| e.url_at(point)).flatten()
            && let Some(url) = crate::links::safe_external_url(&url)
        {
            cx.open_url(url);
            return;
        }
        // Click count picks the granularity, the same mapping every terminal
        // uses: drag, word, line.
        let ty = match event.click_count {
            0 => return,
            1 => SelectionType::Simple,
            2 => SelectionType::Semantic,
            _ => SelectionType::Lines,
        };
        let shift = event.modifiers.shift;
        if ty == SelectionType::Simple {
            // Shift+click extends an existing selection instead of replacing
            // it — the one gesture that reaches text off the bottom of a long
            // drag without redoing the whole thing.
            let extended = shift
                && self
                    .with_active_emulator(cx, |emu| {
                        let extend = emu.has_selection();
                        if extend {
                            emu.update_selection(point, side);
                        }
                        extend
                    })
                    .unwrap_or(false);
            if extended {
                self.selection_drag = Some(SelectionDrag {
                    origin: event.position,
                    position: event.position,
                    armed: true,
                });
                cx.notify();
                return;
            }
            // A plain press clears and arms; the selection itself only begins
            // once the pointer travels far enough to mean it.
            self.with_active_emulator(cx, |emu| emu.clear_selection());
            self.selection_drag = Some(SelectionDrag {
                origin: event.position,
                position: event.position,
                armed: false,
            });
        } else {
            // Word and line selections are complete on the press, so they need
            // no threshold — but keep the drag live so the pointer can extend
            // them at that granularity.
            self.with_active_emulator(cx, |emu| emu.start_selection(ty, point, side));
            self.selection_drag = Some(SelectionDrag {
                origin: event.position,
                position: event.position,
                armed: true,
            });
        }
        cx.notify();
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.report_mouse(
            event.position,
            event.pressed_button,
            false,
            true,
            event.modifiers,
            cx,
        ) {
            return;
        }
        if let Some(drag) = self.scrollbar_drag {
            if event.dragging() {
                self.scrollbar_to_pointer(event.position.y, drag.grab_offset, cx);
            } else {
                self.scrollbar_drag = None;
            }
            return;
        }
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
            if dx.hypot(dy) < SELECTION_DRAG_THRESHOLD {
                return;
            }
            // Threshold tripped: anchor at the *press*, not here, so the
            // selection covers the whole gesture.
            let Some((anchor, side)) = self.grid_point_at(drag.origin, cx) else {
                return;
            };
            self.with_active_emulator(cx, |emu| {
                emu.start_selection(SelectionType::Simple, anchor, side)
            });
            self.selection_drag = Some(SelectionDrag {
                armed: true,
                ..drag
            });
        }
        let Some((point, side)) = self.grid_point_at(event.position, cx) else {
            return;
        };
        self.with_active_emulator(cx, |emu| emu.update_selection(point, side));
        cx.notify();
        self.schedule_selection_scroll(cx);
    }

    fn on_mouse_up(&mut self, event: &MouseUpEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if event.button == MouseButton::Left {
            self.reported_left_mouse_down = false;
        }
        if self.report_mouse(
            event.position,
            Some(event.button),
            true,
            false,
            event.modifiers,
            cx,
        ) {
            return;
        }
        self.selection_drag = None;
        self.selection_scroll_task = None;
        self.scrollbar_drag = None;
    }

    fn on_mouse_up_out(
        &mut self,
        event: &MouseUpEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // This listener sees every window click. Only a press this pane already
        // reported belongs to the PTY; an unrelated UI click must keep bubbling.
        if std::mem::take(&mut self.reported_left_mouse_down) {
            self.report_mouse(
                event.position,
                Some(event.button),
                true,
                false,
                event.modifiers,
                cx,
            );
        }
        self.selection_drag = None;
        self.selection_scroll_task = None;
        self.scrollbar_drag = None;
    }

    /// Copy the selection. Returns whether anything was copied, so the caller
    /// can decide whether to swallow the keystroke.
    fn copy_selection(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(text) = self
            .with_active_emulator(cx, |emu| emu.selection_text())
            .flatten()
        else {
            return false;
        };
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
        true
    }

    fn scroll_active(&mut self, delta_lines: i32, cx: &mut Context<Self>) {
        if delta_lines == 0 {
            return;
        }
        let Some(chat) = self.selected_chat(cx) else {
            return;
        };
        let Some(tabs) = self.chats.get_mut(&chat) else {
            return;
        };
        let active = tabs.active;
        if let Some(tab) = tabs.tabs.get_mut(active) {
            tab.emulator.scroll(delta_lines);
            cx.notify();
        }
    }

    fn schedule_selection_scroll(&mut self, cx: &mut Context<Self>) {
        if self.selection_scroll_task.is_some() {
            return;
        }
        let (Some(drag), Some(geometry)) = (self.selection_drag, self.geometry) else {
            return;
        };
        if !drag.armed || selection_scroll_lines(geometry, drag.position) == 0 {
            return;
        }
        self.selection_scroll_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(SELECTION_SCROLL_TICK_MS))
                .await;
            let _ = this.update(cx, |panel, cx| {
                panel.selection_scroll_task = None;
                panel.step_selection_scroll(cx);
            });
        }));
    }

    fn step_selection_scroll(&mut self, cx: &mut Context<Self>) {
        let (Some(drag), Some(geometry)) = (self.selection_drag, self.geometry) else {
            return;
        };
        if !drag.armed {
            return;
        }
        let lines = selection_scroll_lines(geometry, drag.position);
        if lines == 0 {
            return;
        }
        self.scroll_active(lines, cx);
        if let Some((point, side)) = self.grid_point_at(drag.position, cx) {
            self.with_active_emulator(cx, |emu| emu.update_selection(point, side));
        }
        self.schedule_selection_scroll(cx);
    }

    fn active_scrollbar_metrics(&self, cx: &App) -> Option<ScrollbarMetrics> {
        let geometry = self.geometry?;
        let tab = self.active_tab(cx)?;
        scrollbar_metrics(
            geometry.bounds,
            tab.emulator.rows(),
            tab.emulator.history_lines(),
            tab.emulator.display_offset(),
        )
    }

    fn scrollbar_to_pointer(
        &mut self,
        pointer_y: Pixels,
        grab_offset: f32,
        cx: &mut Context<Self>,
    ) {
        let Some(metrics) = self.active_scrollbar_metrics(cx) else {
            return;
        };
        let thumb_top =
            (f32::from(pointer_y) - metrics.track_top - grab_offset).clamp(0.0, metrics.travel());
        let offset = if metrics.travel() <= 0.0 {
            0
        } else {
            ((1.0 - thumb_top / metrics.travel()) * metrics.history_lines as f32).round() as usize
        };
        self.with_active_emulator(cx, |emu| emu.scroll_to_offset(offset));
        cx.notify();
    }

    fn on_scrollbar_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(metrics) = self.active_scrollbar_metrics(cx) else {
            return;
        };
        window.focus(&self.focus_handle, cx);
        let pointer_on_track = f32::from(event.position.y) - metrics.track_top;
        let grab_offset = if (metrics.thumb_top..=metrics.thumb_top + metrics.thumb_height)
            .contains(&pointer_on_track)
        {
            pointer_on_track - metrics.thumb_top
        } else {
            metrics.thumb_height / 2.0
        };
        self.scrollbar_drag = Some(ScrollbarDrag { grab_offset });
        self.scrollbar_to_pointer(event.position.y, grab_offset, cx);
        cx.stop_propagation();
    }

    fn on_terminal_hover(&mut self, hovered: &bool, _window: &mut Window, cx: &mut Context<Self>) {
        if self.terminal_hovered != *hovered {
            self.terminal_hovered = *hovered;
            if !*hovered {
                self.scrollbar_hovered = false;
            }
            cx.notify();
        }
    }

    fn render_scrollbar(&self, theme: &Theme, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if !self.terminal_hovered {
            return None;
        }
        let metrics = self.active_scrollbar_metrics(cx)?;
        let thumb_width = if self.scrollbar_hovered {
            SCROLLBAR_HOVER_THUMB_WIDTH
        } else {
            SCROLLBAR_THUMB_WIDTH
        };
        Some(
            div()
                .id("terminal-scrollbar")
                .absolute()
                .top(px(0.0))
                .bottom(px(0.0))
                .right(px(0.0))
                .w(px(SCROLLBAR_HIT_WIDTH))
                .cursor_pointer()
                .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                    if this.scrollbar_hovered != *hovered {
                        this.scrollbar_hovered = *hovered;
                        cx.notify();
                    }
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(Self::on_scrollbar_mouse_down),
                )
                .child(
                    div()
                        .absolute()
                        .top(px(SCROLLBAR_TRACK_INSET + metrics.thumb_top))
                        .right(px(2.0))
                        // This is an absolute child inside a fixed-width hit
                        // rail, so the hover expansion changes only paint
                        // geometry and never reflows the terminal.
                        .w(px(thumb_width))
                        .h(px(metrics.thumb_height))
                        .rounded(px(thumb_width / 2.0))
                        .bg(theme.text_faint.opacity(0.52)),
                )
                .into_any_element(),
        )
    }

    // ---- tab management ----

    fn select_tab(&mut self, chat: &str, ix: usize, cx: &mut Context<Self>) {
        if let Some(tabs) = self.chats.get_mut(chat)
            && ix < tabs.tabs.len()
            && tabs.active != ix
        {
            tabs.active = ix;
            cx.notify();
        }
    }

    fn close_tab(&mut self, chat: &str, key: u64, window: &mut Window, cx: &mut Context<Self>) {
        let engine = self.engine(cx);
        let Some(tabs) = self.chats.get_mut(chat) else {
            return;
        };
        let Some(ix) = tabs.tabs.iter().position(|t| t.key == key) else {
            return;
        };
        let tab = tabs.tabs.remove(ix);
        tabs.active = active_after_close(tabs.active, ix, tabs.tabs.len());
        let now_empty = tabs.tabs.is_empty();
        self.drag = None;
        // Closing the LAST terminal closes the drawer too — an empty dock is
        // dead space (user request). Same path as the collapse chevron.
        // Embedded, the SHELL owns emptiness (it falls back to the surface
        // picker) — dispatching here would toggle the bottom drawer instead.
        if now_empty && self.open && !self.embedded {
            window.dispatch_action(Box::new(ToggleTerminal), cx);
        }
        if let (Some(engine), Some(id)) = (engine, tab.terminal_id.clone()) {
            cx.spawn(async move |_, _| {
                let _ = engine
                    .client()
                    .call(
                        methods::CLOSE_TERMINAL,
                        serde_json::json!({ "terminalId": id }),
                    )
                    .await;
            })
            .detach();
        }
        cx.notify();
    }

    fn commit_reorder(&mut self, chat: &str, from: usize, to: usize, cx: &mut Context<Self>) {
        if let Some(tabs) = self.chats.get_mut(chat) {
            let active = tabs.active;
            reorder_tabs(&mut tabs.tabs, from, to);
            tabs.active = active_after_reorder(active, from, to);
        }
        self.drag = None;
        cx.notify();
    }

    fn update_drag_over(&mut self, from: usize, over: usize, cx: &mut Context<Self>) {
        match &mut self.drag {
            Some(drag) if drag.over != over => {
                drag.prev_over = drag.over;
                drag.over = over;
                drag.epoch += 1;
                cx.notify();
            }
            Some(_) => {}
            None => {
                self.drag = Some(DragState {
                    from,
                    over,
                    epoch: 0,
                    prev_over: from,
                });
                cx.notify();
            }
        }
    }

    // ---- render ----

    fn render_tab_bar(&mut self, chat: &str, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = Theme::of(cx).clone();
        let tabs = self.chats.get(chat);
        let (active, count) = tabs.map(|t| (t.active, t.tabs.len())).unwrap_or((0, 0));
        let drag = self
            .drag
            .as_ref()
            .map(|d| (d.from, d.over, d.epoch, d.prev_over));
        let chat_owned = chat.to_string();

        let tab_elements: Vec<_> = tabs
            .map(|tabs| {
                tabs.tabs
                    .iter()
                    .enumerate()
                    .map(|(ix, tab)| {
                        let selected = ix == active;
                        let key = tab.key;
                        // Contextual label (user request): the OSC title —
                        // the shell's own cwd/command name — wins over the
                        // fixed "Terminal N" fallback.
                        let title = Self::display_title(tab);
                        let exited = tab.exited.is_some();
                        (ix, key, title, selected, exited)
                    })
                    .collect()
            })
            .unwrap_or_default();

        let bar_chat = chat_owned.clone();
        let drop_chat = chat_owned.clone();
        // Holt terminal-panel.tsx: `flex h-10 items-center border-b
        // border-white/[0.07] pl-2 pr-1.5` on the #090909 panel — no separate
        // bar fill.
        div()
            .id("terminal-tab-bar")
            .h(px(TAB_BAR_HEIGHT))
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .pl(px(8.0))
            .pr(px(6.0))
            .on_drag_move::<TabDragPayload>(cx.listener(
                move |this, event: &gpui::DragMoveEvent<TabDragPayload>, _, cx| {
                    let payload = event.drag(cx);
                    if payload.chat != bar_chat {
                        return;
                    }
                    let from = payload.from;
                    let rel_x = f32::from(event.event.position.x) - f32::from(event.bounds.left());
                    let over = drop_index(rel_x, TAB_WIDTH, count);
                    this.update_drag_over(from, over, cx);
                },
            ))
            .on_drop::<TabDragPayload>(cx.listener(move |this, payload: &TabDragPayload, _, cx| {
                if payload.chat != drop_chat {
                    this.drag = None;
                    cx.notify();
                    return;
                }
                let to = this.drag.as_ref().map(|d| d.over).unwrap_or(payload.from);
                let chat = drop_chat.clone();
                this.commit_reorder(&chat, payload.from, to, cx);
            }))
            .children(
                tab_elements
                    .into_iter()
                    .map(|(ix, key, title, selected, exited)| {
                        let chat_select = chat_owned.clone();
                        let chat_close = chat_owned.clone();
                        let chat_close2 = chat_owned.clone();
                        let chat_drag = chat_owned.clone();
                        let ghost_title = title.clone();
                        // Holt tab: `h-7 rounded-lg pl-2 pr-1 gap-1.5 text-xs`,
                        // terminal glyph + label + close; active = white/8 wash.
                        let (text_color, bg, glyph_alpha) = if selected {
                            (theme.text, crate::theme::ink(0.08), 0.8)
                        } else {
                            (
                                theme.text_muted.opacity(0.6),
                                gpui::transparent_black(),
                                0.6,
                            )
                        };
                        let close_btn = div()
                            .id(("terminal-tab-close", key))
                            .size(px(20.0))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(6.0))
                            .when(!selected, |el| el.invisible())
                            .cursor_pointer()
                            .hover(|s| s.bg(crate::theme::ink(0.09)))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.close_tab(&chat_close2, key, window, cx);
                            }))
                            .child(
                                crate::icons::icon(crate::icons::CLOSE)
                                    .size(px(12.0))
                                    .text_color(theme.text_muted.opacity(0.8)),
                            );
                        let tab_el = div()
                            .id(("terminal-tab", key))
                            .w(px(TAB_WIDTH))
                            .h(px(28.0))
                            .flex_none()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .pl(px(8.0))
                            .pr(px(4.0))
                            .rounded(px(8.0))
                            // holt terminal-panel.tsx tab: `transition-colors`.
                            .bg(motion::hover_blend(
                                &format!("term-tab-{key}"),
                                bg,
                                theme.element_hover,
                            ))
                            .on_hover(motion::hover_listener(format!("term-tab-{key}")))
                            .text_size(crate::typography::ui_rems(12.0))
                            .text_color(text_color)
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.select_tab(&chat_select, ix, cx);
                            }))
                            // Middle-click closes.
                            .on_mouse_down(
                                MouseButton::Middle,
                                cx.listener(move |this, _, window, cx| {
                                    this.close_tab(&chat_close, key, window, cx);
                                }),
                            )
                            .on_drag(
                                TabDragPayload {
                                    chat: chat_drag,
                                    from: ix,
                                    title: ghost_title,
                                },
                                |payload, _point, _, cx| {
                                    let title = payload.title.clone();
                                    cx.stop_propagation();
                                    cx.new(|_| TabGhost { title })
                                },
                            )
                            .when(exited, |el| el.opacity(0.55))
                            .child(
                                crate::icons::icon(crate::icons::TERMINAL)
                                    .size(px(16.0))
                                    .text_color(text_color.opacity(glyph_alpha)),
                            )
                            .child(div().flex_1().min_w_0().truncate().child(title))
                            .child(close_btn);

                        // Sliding transform while a sibling is dragged over: animate
                        // 150 ms between committed offsets.
                        match drag {
                            Some((from, over, epoch, prev_over)) if ix != from => {
                                let target = slide_offset(ix, from, over) * TAB_WIDTH;
                                let start = slide_offset(ix, from, prev_over) * TAB_WIDTH;
                                div()
                                    .relative()
                                    .child(tab_el.with_animation(
                                        ("terminal-tab-slide", key | ((epoch as u64) << 32)),
                                        TAB_SLIDE.animation(),
                                        move |el, t| el.left(px(motion::lerp(start, target, t))),
                                    ))
                                    .into_any_element()
                            }
                            // Invisible spacer — the ghost carries the tab; a
                            // dimmed original overlapped the sibling that
                            // slides into the vacated slot.
                            Some((from, ..)) if ix == from => div()
                                .w(px(TAB_WIDTH))
                                .h(px(28.0))
                                .flex_none()
                                .into_any_element(),
                            _ => tab_el.into_any_element(),
                        }
                    }),
            )
            .child(
                div()
                    .id("terminal-new-tab")
                    .size(px(28.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(8.0))
                    .cursor_pointer()
                    // holt terminal-panel.tsx icon buttons: `transition-colors`.
                    .bg(motion::hover_blend(
                        "term-new-tab",
                        gpui::transparent_black(),
                        crate::theme::ink(0.05),
                    ))
                    .on_hover(motion::hover_listener("term-new-tab"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(chat) = this.selected_chat(cx) {
                            this.open_tab(chat, cx);
                        }
                    }))
                    .child(
                        crate::icons::icon(crate::icons::PLUS)
                            .size(px(16.0))
                            .text_color(theme.text_muted.opacity(0.6)),
                    ),
            )
            // Collapse chevron pinned right (holt "Hide terminal" ⌘J).
            .child(div().flex_1())
            .child(
                div()
                    .id("terminal-collapse")
                    .size(px(28.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(8.0))
                    .cursor_pointer()
                    .bg(motion::hover_blend(
                        "term-collapse",
                        gpui::transparent_black(),
                        crate::theme::ink(0.05),
                    ))
                    .on_hover(motion::hover_listener("term-collapse"))
                    .on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(ToggleTerminal), cx);
                    })
                    .child(
                        crate::icons::icon(crate::icons::ALT_ARROW_DOWN)
                            .size(px(13.0))
                            .text_color(theme.text_muted.opacity(0.55)),
                    ),
            )
    }
}

enum StreamDisposition {
    Continue,
    Stop,
}

impl gpui::EntityInputHandler for TerminalPane {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        actual: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let units: Vec<_> = self.marked.encode_utf16().collect();
        let range = range.start.min(units.len())..range.end.min(units.len());
        *actual = Some(range.clone());
        Some(String::from_utf16_lossy(&units[range]))
    }
    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<gpui::UTF16Selection> {
        Some(gpui::UTF16Selection {
            range: self.marked_selection.clone(),
            reversed: false,
        })
    }
    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        (!self.marked.is_empty()).then(|| 0..self.marked.encode_utf16().count())
    }
    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.marked.clear();
        self.marked_selection = 0..0;
        cx.notify();
    }
    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked.clear();
        self.marked_selection = 0..0;
        self.queue_input(text.as_bytes(), cx);
        cx.notify();
    }
    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selection: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut units: Vec<_> = self.marked.encode_utf16().collect();
        let range = range.unwrap_or(0..units.len());
        let start = range.start.min(units.len());
        let end = range.end.max(start).min(units.len());
        units.splice(start..end, text.encode_utf16());
        self.marked = String::from_utf16_lossy(&units);
        self.marked_selection = selection
            .map(|r| (start + r.start).min(units.len())..(start + r.end).min(units.len()))
            .unwrap_or(units.len()..units.len());
        cx.notify();
    }
    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: gpui::Bounds<Pixels>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Bounds<Pixels>> {
        let g = self.geometry?;
        let cursor = self.active_tab(cx)?.emulator.cursor()?;
        Some(gpui::Bounds::new(
            gpui::point(
                g.origin.x + px(cursor.col as f32 * g.cell_w),
                g.origin.y + px(cursor.row as f32 * g.line_h),
            ),
            gpui::size(px(g.cell_w), px(g.line_h)),
        ))
    }
    fn character_index_for_point(
        &mut self,
        _: gpui::Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        Some(0)
    }
}

impl Drop for TerminalPane {
    fn drop(&mut self) {
        // An in-flight OpenTerminal must finish so its unattached-session
        // branch can release the PTY even after the window has disappeared.
        for tabs in self.chats.values_mut() {
            for tab in &mut tabs.tabs {
                if let Some(run) = tab._run.take() {
                    run.detach();
                }
            }
        }
    }
}

impl Render for TerminalPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.focus_subs.is_empty() {
            self.focus_subs
                .push(cx.on_focus(&self.focus_handle, window, |this, _, cx| {
                    this.report_focus(true, cx)
                }));
            self.focus_subs
                .push(cx.on_blur(&self.focus_handle, window, |this, _, cx| {
                    this.report_focus(false, cx)
                }));
        }
        let theme = Theme::of(cx).clone();
        // Heal drag state if the pointer was released outside the bar.
        if self.drag.is_some() && !cx.has_active_drag() {
            self.drag = None;
        }
        // Embedded, the RIGHT PANE's own surface shows through — a second
        // fill here stacked another shade on the pane (user report); the
        // drawer keeps its own tone.
        let panel_bg: Option<gpui::Hsla> = (!self.embedded).then(|| terminal_panel_bg(&theme));
        let Some(chat) = self.selected_chat(cx) else {
            return div()
                .size_full()
                .when_some(panel_bg, |el, bg| el.bg(bg))
                .font_family(theme.font_sans_fixed.clone())
                .flex()
                .items_center()
                .justify_center()
                .text_size(crate::typography::ui_rems(12.0))
                .text_color(theme.text_faint)
                .child(SharedString::from(t!(
                    "terminal_panel.pane.select_chat_hint"
                )))
                .into_any_element();
        };
        let focused = self.focus_handle.is_focused(window);
        let scrollbar = self.render_scrollbar(&theme, cx);

        // Embedded (right-pane surface host): the shell's surface tabs
        // replace the internal bar.
        let tab_bar: Option<gpui::AnyElement> =
            (!self.embedded).then(|| self.render_tab_bar(&chat, cx).into_any_element());
        div()
            .size_full()
            .flex()
            .flex_col()
            // Terminal chrome is fixed Geist; TerminalElement measures and
            // paints its viewport independently with the technical mono role.
            .font_family(theme.font_sans_fixed.clone())
            .when_some(panel_bg, |el, bg| el.bg(bg))
            .children(tab_bar)
            .when_some(self.stream_notice.clone(), |d, notice| {
                d.child(
                    div()
                        .px_2()
                        .py_1()
                        .text_color(theme.text_muted)
                        .child(notice),
                )
            })
            .when(self.search_open, |d| {
                d.child(
                    div()
                        .h_9()
                        .flex_none()
                        .flex()
                        .items_center()
                        .px_2()
                        .gap_1()
                        .on_action(cx.listener(
                            |this, _: &crate::composer::MentionEscape, window, cx| {
                                this.search_open = false;
                                window.focus(&this.focus_handle, cx);
                                cx.notify();
                            },
                        ))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .h_7()
                                .overflow_hidden()
                                .child(self.search.clone()),
                        )
                        .when(!self.search_match, |d| {
                            d.child(
                                div()
                                    .text_color(theme.text_muted)
                                    .child(t!("terminal_panel.search.no_matches")),
                            )
                        })
                        .child(
                            super::panel::tool(
                                "terminal-find-prev",
                                crate::icons::ARROW_UP,
                                t!("terminal_panel.search.prev"),
                                cx,
                            )
                            .on_click(cx.listener(|this, _, _, cx| this.find(true, false, cx))),
                        )
                        .child(
                            super::panel::tool(
                                "terminal-find-next",
                                crate::icons::ALT_ARROW_DOWN,
                                t!("terminal_panel.search.next"),
                                cx,
                            )
                            .on_click(cx.listener(|this, _, _, cx| this.find(false, false, cx))),
                        )
                        .child(
                            super::panel::tool(
                                "terminal-find-close",
                                crate::icons::CLOSE,
                                t!("terminal_panel.search.close"),
                                cx,
                            )
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.search_open = false;
                                    window.focus(&this.focus_handle, cx);
                                    cx.notify();
                                },
                            )),
                        ),
                )
            })
            .when(!self.running(cx), |d| {
                d.child(
                    div()
                        .h_8()
                        .flex()
                        .items_center()
                        .px_2()
                        .gap_2()
                        .child(t!("terminal_panel.pane.exited"))
                        .child(
                            super::panel::tool(
                                "terminal-restart",
                                crate::icons::RESTART,
                                t!("terminal_panel.pane.restart"),
                                cx,
                            )
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.restart(cx);
                                    window.focus(&this.focus_handle, cx);
                                },
                            )),
                        ),
                )
            })
            .child(
                div()
                    .id("terminal-body")
                    .relative()
                    .occlude()
                    .flex_1()
                    .min_h_0()
                    .key_context("Terminal")
                    .track_focus(&self.focus_handle)
                    .on_hover(cx.listener(Self::on_terminal_hover))
                    .on_key_down(cx.listener(Self::on_key_down))
                    .on_action(cx.listener(|this, _: &crate::composer::Copy, _, cx| {
                        this.copy_selection(cx);
                    }))
                    .on_action(cx.listener(|this, _: &crate::composer::Paste, _, cx| {
                        this.paste_clipboard(cx)
                    }))
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
                    .on_mouse_down(MouseButton::Right, cx.listener(Self::on_mouse_down))
                    .on_mouse_down(MouseButton::Middle, cx.listener(Self::on_mouse_down))
                    .on_mouse_move(cx.listener(Self::on_mouse_move))
                    // Bound on the window, not the element: a drag that ends
                    // outside the panel still has to end the gesture. PTY mouse
                    // reporting is limited to presses that began in this pane.
                    .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up_out))
                    .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
                    .on_mouse_up(MouseButton::Right, cx.listener(Self::on_mouse_up))
                    .on_mouse_up(MouseButton::Middle, cx.listener(Self::on_mouse_up))
                    .on_scroll(cx.listener(|this, event: &gpui::ScrollEvent, _, cx| {
                        let lines = match event.delta {
                            ScrollDelta::Lines(delta) => delta.y,
                            ScrollDelta::Pixels(delta) => {
                                f32::from(delta.y) / super::view::TERM_LINE_HEIGHT
                            }
                        };
                        let step = lines.round() as i32;
                        if !event.modifiers.shift {
                            let geometry = this.geometry;
                            let bytes = geometry.and_then(|g| {
                                let hit = cell_at(
                                    f32::from(event.position.x - g.origin.x),
                                    f32::from(event.position.y - g.origin.y),
                                    g.cell_w,
                                    g.line_h,
                                    g.cols as usize,
                                    g.rows as usize,
                                );
                                this.active_tab(cx).and_then(|t| {
                                    t.emulator.mouse_bytes(
                                        if step > 0 { 64 } else { 65 },
                                        false,
                                        false,
                                        hit.row,
                                        hit.col,
                                        0,
                                    )
                                })
                            });
                            if let Some(bytes) = bytes {
                                for _ in 0..step.unsigned_abs().min(32) {
                                    this.queue_input(&bytes, cx);
                                }
                                return;
                            }
                            if this
                                .active_tab(cx)
                                .is_some_and(|t| t.emulator.alternate_screen())
                            {
                                let key = if step > 0 { "up" } else { "down" };
                                let app = this
                                    .active_tab(cx)
                                    .is_some_and(|t| t.emulator.app_cursor_mode());
                                if let Some(bytes) =
                                    keystroke_bytes(key, None, &gpui::Modifiers::default(), app)
                                {
                                    for _ in 0..step.unsigned_abs().min(32) {
                                        this.queue_input(&bytes, cx);
                                    }
                                }
                                return;
                            }
                        }
                        this.scroll_active(step, cx);
                    }))
                    .child(TerminalElement::new(cx.entity(), focused))
                    .children(scrollbar),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn height_clamps_between_160_and_55vh() {
        assert_eq!(clamp_terminal_height(300.0, 900.0), 300.0);
        assert_eq!(clamp_terminal_height(10.0, 900.0), 160.0);
        assert_eq!(clamp_terminal_height(4000.0, 900.0), 900.0 * 0.55);
        // Tiny windows: min wins over the 55vh cap.
        assert_eq!(clamp_terminal_height(200.0, 100.0), 160.0);
        assert_eq!(clamp_terminal_height(f32::NAN, 900.0), 160.0);
    }

    #[test]
    fn backoff_doubles_and_caps() {
        assert_eq!(backoff_ms(0), 500);
        assert_eq!(backoff_ms(1), 1000);
        assert_eq!(backoff_ms(2), 2000);
        assert_eq!(backoff_ms(3), 4000);
        assert_eq!(backoff_ms(4), 8000);
        assert_eq!(backoff_ms(10), 8000);
        assert_eq!(backoff_ms(u32::MAX), 8000);
    }

    #[gpui::test]
    fn terminal_macos_control_keys_reach_input_queue(cx: &mut gpui::TestAppContext) {
        use gpui::EntityInputHandler;

        let cx = cx.add_empty_window();
        let state = cx.new(|_| AppState::new());
        let pane = cx.new(|cx| {
            let mut pane = TerminalPane::new(state, "chat".into(), cx);
            pane.chats.insert(
                "chat".into(),
                ChatTabs {
                    active: 0,
                    tabs: vec![TerminalTab {
                        key: 1,
                        title: "Terminal".into(),
                        terminal_id: None,
                        emulator: Emulator::new(80, 24),
                        exited: None,
                        last_seq: 0,
                        coalescer: InputCoalescer::default(),
                        flush_task: None,
                        write_task: None,
                        resize_task: None,
                        _run: None,
                    }],
                },
            );
            pane
        });
        // Match the event shape produced by GPUI's macOS backend:
        // Enter and Tab carry key_char even though they are not printable.
        for (key, key_char, expected) in [
            ("enter", Some("\n"), b"\r".as_slice()),
            ("tab", Some("\t"), b"\t".as_slice()),
            ("shift-tab", None, b"\x1b[Z".as_slice()),
            ("backspace", None, b"\x7f".as_slice()),
            ("escape", None, b"\x1b".as_slice()),
            ("a", Some("a"), b"".as_slice()),
            ("space", Some(" "), b"".as_slice()),
            ("ctrl-c", Some("c"), b"\x03".as_slice()),
            ("cmd-k", Some("k"), b"".as_slice()),
        ] {
            cx.update(|window, cx| {
                pane.update(cx, |pane, cx| {
                    pane.replace_text_in_range(None, "echo test", window, cx);
                    let mut keystroke = gpui::Keystroke::parse(key).unwrap();
                    keystroke.key_char = key_char.map(str::to_owned);
                    pane.on_key_down(
                        &KeyDownEvent {
                            keystroke,
                            is_held: false,
                            prefer_character_input: false,
                        },
                        window,
                        cx,
                    );
                    let tab = pane.tab_mut("chat", 1).unwrap();
                    assert_eq!(
                        tab.coalescer.take(),
                        [b"echo test".as_slice(), expected].concat(),
                        "{key}"
                    );
                    tab.flush_task = None;
                })
            });
        }
        cx.update(|window, cx| {
            pane.update(cx, |pane, cx| {
                pane.replace_and_mark_text_in_range(None, "ni", Some(2..2), window, cx);
                let mut keystroke = gpui::Keystroke::parse("enter").unwrap();
                keystroke.key_char = Some("\n".into());
                pane.on_key_down(
                    &KeyDownEvent {
                        keystroke,
                        is_held: false,
                        prefer_character_input: false,
                    },
                    window,
                    cx,
                );
                assert_eq!(pane.marked, "ni");
                assert!(pane.tab_mut("chat", 1).unwrap().coalescer.is_empty());
                pane.replace_text_in_range(None, "\u{4f60}", window, cx);
                assert_eq!(
                    pane.tab_mut("chat", 1).unwrap().coalescer.take(),
                    "\u{4f60}".as_bytes(),
                );
            });
        });
    }

    struct MouseHost {
        pane: Entity<TerminalPane>,
        clicks: std::rc::Rc<std::cell::Cell<usize>>,
        _observe: Subscription,
    }

    impl Render for MouseHost {
        fn render(&mut self, _: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let clicks = self.clicks.clone();
            div()
                .size_full()
                .flex()
                .child(
                    div()
                        .id("outside-click-target")
                        .debug_selector(|| "outside-click-target".into())
                        .w(px(120.))
                        .h_full()
                        .on_click(move |_, _, _| clicks.set(clicks.get() + 1)),
                )
                .child(div().flex_1().min_w_0().h_full().child(self.pane.clone()))
        }
    }

    fn mount_mouse_reporting_pane(
        cx: &mut gpui::TestAppContext,
    ) -> (
        Entity<TerminalPane>,
        &mut gpui::VisualTestContext,
        std::rc::Rc<std::cell::Cell<usize>>,
    ) {
        cx.update(|cx| cx.set_global(Theme::default()));
        let state = cx.new(|_| AppState::new());
        let pane = cx.new(|cx| {
            let mut pane = TerminalPane::new(state, "chat".into(), cx);
            let mut emulator = Emulator::new(80, 24);
            emulator.feed(b"\x1b[?1000h\x1b[?1006h");
            pane.chats.insert(
                "chat".into(),
                ChatTabs {
                    active: 0,
                    tabs: vec![TerminalTab {
                        key: 1,
                        title: "Terminal".into(),
                        terminal_id: None,
                        emulator,
                        exited: None,
                        last_seq: 0,
                        coalescer: InputCoalescer::default(),
                        flush_task: None,
                        write_task: None,
                        resize_task: None,
                        _run: None,
                    }],
                },
            );
            pane
        });
        let clicks = std::rc::Rc::new(std::cell::Cell::new(0));
        let pane_for_host = pane.clone();
        let clicks_for_host = clicks.clone();
        let (_host, visual) = cx.add_window_view(move |_, cx| {
            let _observe = cx.observe(&pane_for_host, |_, _, cx| cx.notify());
            MouseHost {
                pane: pane_for_host,
                clicks: clicks_for_host,
                _observe,
            }
        });
        visual.simulate_resize(gpui::size(px(800.), px(600.)));
        visual.run_until_parked();
        (pane, visual, clicks)
    }

    #[gpui::test]
    fn mouse_reporting_does_not_swallow_unrelated_outside_clicks(cx: &mut gpui::TestAppContext) {
        let (pane, visual, clicks) = mount_mouse_reporting_pane(cx);
        let target = visual.debug_bounds("outside-click-target").unwrap();

        visual.simulate_click(target.center(), Default::default());
        visual.run_until_parked();
        assert_eq!(clicks.get(), 1, "an ordinary outside click must dispatch");

        visual.simulate_click(
            target.center(),
            gpui::Modifiers {
                shift: true,
                ..Default::default()
            },
        );
        assert_eq!(clicks.get(), 2, "shift-click must keep working too");
        pane.update(visual, |pane, _| {
            assert!(
                pane.tab_mut("chat", 1).unwrap().coalescer.is_empty(),
                "an unrelated UI click must not write mouse bytes to the PTY"
            );
        });
    }

    #[gpui::test]
    fn mouse_reporting_still_releases_a_terminal_press_outside(cx: &mut gpui::TestAppContext) {
        let (pane, visual, clicks) = mount_mouse_reporting_pane(cx);
        let geometry = pane.read_with(visual, |pane, _| pane.geometry.unwrap());
        let start = gpui::point(
            geometry.origin.x + px(geometry.cell_w * 2.5),
            geometry.origin.y + px(geometry.line_h * 1.5),
        );
        let outside = visual
            .debug_bounds("outside-click-target")
            .unwrap()
            .center();

        visual.simulate_mouse_down(start, MouseButton::Left, Default::default());
        let press = pane.update(visual, |pane, _| {
            let tab = pane.tab_mut("chat", 1).unwrap();
            tab.flush_task = None;
            tab.coalescer.take()
        });
        assert!(press.ends_with(b"M"), "missing PTY press: {press:?}");

        visual.simulate_mouse_move(outside, MouseButton::Left, Default::default());
        visual.simulate_mouse_up(outside, MouseButton::Left, Default::default());
        let release = pane.update(visual, |pane, _| {
            let tab = pane.tab_mut("chat", 1).unwrap();
            tab.flush_task = None;
            tab.coalescer.take()
        });
        assert!(
            release.ends_with(b"m"),
            "a terminal-originated drag still needs its PTY release: {release:?}"
        );
        assert_eq!(
            clicks.get(),
            0,
            "a drag from the terminal is not a UI click"
        );
    }

    fn test_geometry() -> GridGeometry {
        GridGeometry {
            bounds: gpui::Bounds::new(
                gpui::point(px(10.0), px(20.0)),
                gpui::size(px(300.0), px(200.0)),
            ),
            origin: gpui::point(px(18.0), px(28.0)),
            cell_w: 8.0,
            line_h: 20.0,
            cols: 35,
            rows: 9,
        }
    }

    #[test]
    fn selection_edge_scroll_uses_terminal_direction() {
        let geometry = test_geometry();
        assert!(selection_scroll_lines(geometry, gpui::point(px(20.0), px(28.0))) > 0);
        assert_eq!(
            selection_scroll_lines(geometry, gpui::point(px(20.0), px(100.0))),
            0
        );
        assert!(selection_scroll_lines(geometry, gpui::point(px(20.0), px(208.0))) < 0);
    }

    #[test]
    fn scrollbar_thumb_maps_history_top_and_bottom() {
        let bounds = test_geometry().bounds;
        assert!(scrollbar_metrics(bounds, 20, 0, 0).is_none());

        let bottom = scrollbar_metrics(bounds, 20, 80, 0).unwrap();
        let top = scrollbar_metrics(bounds, 20, 80, 80).unwrap();
        assert!((bottom.thumb_height - 38.4).abs() < 0.01);
        assert!((bottom.thumb_top - bottom.travel()).abs() < 0.01);
        assert_eq!(top.thumb_top, 0.0);
        assert_eq!(top.thumb_height, bottom.thumb_height);
    }

    #[test]
    fn reorder_moves_forward_and_backward() {
        let mut v = vec!["a", "b", "c", "d"];
        reorder_tabs(&mut v, 0, 2);
        assert_eq!(v, ["b", "c", "a", "d"]);
        reorder_tabs(&mut v, 3, 0);
        assert_eq!(v, ["d", "b", "c", "a"]);
        // Out-of-range / no-op moves leave the vec untouched.
        reorder_tabs(&mut v, 9, 0);
        reorder_tabs(&mut v, 1, 1);
        assert_eq!(v, ["d", "b", "c", "a"]);
    }

    #[test]
    fn drop_index_quantizes_and_clamps() {
        assert_eq!(drop_index(-10.0, 150.0, 3), 0);
        assert_eq!(drop_index(0.0, 150.0, 3), 0);
        assert_eq!(drop_index(149.0, 150.0, 3), 0);
        assert_eq!(drop_index(150.0, 150.0, 3), 1);
        assert_eq!(drop_index(700.0, 150.0, 3), 2);
        assert_eq!(drop_index(50.0, 150.0, 0), 0);
    }

    #[test]
    fn slide_offsets_shift_toward_the_gap() {
        // Dragging 0 over 2: tabs 1 and 2 slide left one slot.
        assert_eq!(slide_offset(0, 0, 2), 0.0);
        assert_eq!(slide_offset(1, 0, 2), -1.0);
        assert_eq!(slide_offset(2, 0, 2), -1.0);
        assert_eq!(slide_offset(3, 0, 2), 0.0);
        // Dragging 3 over 1: tabs 1 and 2 slide right.
        assert_eq!(slide_offset(0, 3, 1), 0.0);
        assert_eq!(slide_offset(1, 3, 1), 1.0);
        assert_eq!(slide_offset(2, 3, 1), 1.0);
        assert_eq!(slide_offset(3, 3, 1), 0.0);
        // Hovering the origin: nothing moves.
        for ix in 0..4 {
            assert_eq!(slide_offset(ix, 2, 2), 0.0);
        }
    }

    #[test]
    fn active_index_tracks_reorders() {
        // The active tab itself moves.
        assert_eq!(active_after_reorder(1, 1, 3), 3);
        // A tab hopping over the active one from the left shifts it down.
        assert_eq!(active_after_reorder(2, 0, 3), 1);
        // …and from the right shifts it up.
        assert_eq!(active_after_reorder(1, 3, 0), 2);
        // Disjoint moves leave it alone.
        assert_eq!(active_after_reorder(0, 2, 3), 0);
    }

    #[test]
    fn active_index_tracks_closes() {
        assert_eq!(active_after_close(2, 0, 3), 1); // close left of active
        assert_eq!(active_after_close(1, 1, 2), 1); // close active mid-list
        assert_eq!(active_after_close(2, 2, 2), 1); // close active at tail
        assert_eq!(active_after_close(0, 0, 0), 0); // last tab closed
    }

    #[test]
    fn exit_message_format() {
        // The production call and this assertion are two separate catalog
        // reads; hold the locale so a concurrent switching test cannot flip
        // the language between them.
        let _locale = crate::i18n::tests::locale_lock();
        let text = String::from_utf8(exit_message(0)).unwrap();
        assert!(text.contains(t!("terminal_panel.notice.process_exited", code = 0).as_ref()));
        let text = String::from_utf8(exit_message(137)).unwrap();
        assert!(text.contains(t!("terminal_panel.notice.process_exited", code = 137).as_ref()));
        assert!(text.starts_with("\r\n"));
        assert!(text.ends_with("\r\n"));
    }

    #[test]
    fn shell_titles() {
        assert_eq!(shell_title("/bin/zsh"), "zsh");
        assert_eq!(shell_title("/usr/local/bin/fish"), "fish");
        assert_eq!(shell_title("C:\\Windows\\System32\\cmd.exe"), "cmd.exe");
        assert_eq!(shell_title("bash"), "bash");
        assert_eq!(shell_title(""), "terminal");
    }

    #[test]
    fn stream_events_deserialize_per_contract() {
        let data: TerminalEvent =
            serde_json::from_str(r#"{"type":"data","seq":7,"data":"aGk="}"#).unwrap();
        assert_eq!(
            data,
            TerminalEvent::Data {
                seq: 7,
                data: "aGk=".into()
            }
        );
        let exit: TerminalEvent =
            serde_json::from_str(r#"{"type":"exit","seq":8,"exitCode":130}"#).unwrap();
        assert_eq!(
            exit,
            TerminalEvent::Exit {
                seq: 8,
                exit_code: 130,
                signal: None
            }
        );
        let session: TerminalSession =
            serde_json::from_str(r#"{"id":"t1","cwd":"/w","shell":"/bin/zsh"}"#).unwrap();
        assert_eq!(session.id, "t1");
        assert_eq!(session.shell, "/bin/zsh");
    }

    #[test]
    fn base64_round_trip_and_tolerance() {
        assert_eq!(decode_base64("aGk="), b"hi".to_vec());
        assert_eq!(
            decode_base64("aGk"),
            b"hi".to_vec(),
            "unpadded input tolerated"
        );
        assert_eq!(
            decode_base64("!!!"),
            Vec::<u8>::new(),
            "garbage decodes to nothing"
        );
        assert_eq!(encode_base64(b"hi"), "aGk=");
    }

    #[test]
    fn exit_message_feeds_cleanly_through_the_emulator() {
        let _locale = crate::i18n::tests::locale_lock();
        let mut emulator = Emulator::new(40, 4);
        emulator.feed(b"$ done");
        emulator.feed(&exit_message(1));
        assert_eq!(
            emulator.row_text(1),
            t!("terminal_panel.notice.process_exited", code = 1).as_ref()
        );
    }
}
