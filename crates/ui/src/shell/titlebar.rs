//! Titlebar chrome: geometry constants, cluster/caption rendering, and the
//! platform caption buttons. Child module of `shell` so it renders straight
//! off `Shell`'s private state.

use super::*;
use crate::i18n::t;

// ---------------------------------------------------------------------------
// Traffic-light-aware titlebar layout
// ---------------------------------------------------------------------------

/// Where the top-left window-control cluster starts, in px from the window's
/// left edge (holt window-controls.tsx: `left: fullscreen ? 12 : 88`). The
/// frameless hiddenInset chrome puts the macOS traffic lights at {14,15};
/// fullscreen hides them and the cluster reclaims the inset.
pub fn titlebar_cluster_start(fullscreen: bool) -> f32 {
    if fullscreen { 12.0 } else { 88.0 }
}

/// Width of the spacer ahead of the control cluster for a strip that already
/// carries `container_pad` px of its own left padding, given the cluster's
/// (tweened) start.
pub fn titlebar_spacer_width(cluster_start: f32, container_pad: f32) -> f32 {
    (cluster_start - container_pad).max(0.0)
}

/// Within-group rhythm for Back/Forward.
pub const TITLEBAR_CONTROL_GAP: f32 = 2.0;
/// Structural separation between titlebar groups: sidebar, navigation,
/// transcript identity, and trailing actions.
pub const TITLEBAR_GROUP_GAP: f32 = Theme::SPACE_SM;
/// Breathing room between the navigation cluster and transcript identity.
pub const TITLEBAR_IDENTITY_GAP: f32 = Theme::SPACE_MD;
/// A 28px action centered in the 38px titlebar with its 2px downward optical
/// shift lands 6px from the top; use the same inset at the trailing edge.
pub const TITLEBAR_ACTION_EDGE_INSET: f32 = 6.0;
/// Cluster geometry through the new-session `+`'s own 24px button: sidebar
/// toggle (24), group gap, history pair (24+2+24), group gap, `+` (24).
/// [`Shell::collapsed_content_start`] parks on the group gap past it.
const TITLEBAR_CLUSTER_PREFIX: f32 =
    24.0 + TITLEBAR_GROUP_GAP + (24.0 * 2.0 + TITLEBAR_CONTROL_GAP) + TITLEBAR_GROUP_GAP + 24.0;

/// Width of the persistent top-left button cluster itself: a 24px sidebar
/// trigger, an 8px group gap, and two 24px history buttons on a 2px rhythm.
/// The conditional new-session `+` rides its own slot
/// ([`TITLEBAR_ACTION_SLOT_WIDTH`]).
pub const CLUSTER_BUTTONS_WIDTH: f32 = 24.0 * 3.0 + TITLEBAR_GROUP_GAP + TITLEBAR_CONTROL_GAP;
/// Extra width consumed when the new-session `+` joins the cluster: its own
/// 24px button behind an 8px group gap.
pub const TITLEBAR_ACTION_SLOT_WIDTH: f32 = 24.0 + TITLEBAR_GROUP_GAP;
/// Horizontal inset owned by the titlebar control row itself. Keep this value
/// paired with [`Shell::titlebar_spacer`]: using a different number for the
/// spacer shifts every control while leaving the declared cluster geometry
/// unchanged.
const TITLEBAR_CLUSTER_PAD: f32 = 10.0;

/// Width of a row of `count` Linux caption buttons, drawn at the cluster's
/// own 24px-button / 2px-gap rhythm.
pub fn caption_buttons_width(count: usize) -> f32 {
    if count == 0 {
        return 0.0;
    }
    count as f32 * 24.0 + (count as f32 - 1.0) * 2.0
}

/// Where the cluster's first button starts, from the window's left edge.
/// `linux_left_captions` is the number of caption buttons holt draws at the
/// top-left on Linux (GNOME `close:…` layouts) — the app cluster follows them
/// at the shared 2px rhythm. Windows never renders the overlay cluster: its
/// titlebar is the dedicated strip in normal flow.
pub fn cluster_buttons_start(is_macos: bool, fullscreen: bool, linux_left_captions: usize) -> f32 {
    if is_macos {
        titlebar_cluster_start(fullscreen)
    } else if linux_left_captions > 0 {
        10.0 + caption_buttons_width(linux_left_captions) + 2.0
    } else {
        10.0
    }
}

impl Shell {
    /// The animated spacer clearing the macOS traffic lights ahead of a
    /// titlebar control cluster. Fullscreen toggles tween the cluster start
    /// over 200ms ease-out ([`RESIZE`]; reduced motion snaps).
    /// `None` off macOS — no phantom flex child.
    pub(super) fn titlebar_spacer(&self, container_pad: f32) -> Option<AnyElement> {
        if !cfg!(target_os = "macos") {
            return None;
        }
        let fullscreen = self.fullscreen.unwrap_or(false);
        // The tween runs in cluster-start coordinates; the spacer is that
        // minus the container's own padding.
        let start = self.eval_tween(self.titlebar_tween, titlebar_cluster_start(fullscreen));
        let width = titlebar_spacer_width(start, container_pad);
        Some(div().flex_none().h_full().w(px(width)).into_any_element())
    }

    /// The header's content row with the animated left inset — the native port
    /// of holt __root.tsx `transition-[padding-left] duration-200 ease-out` +
    /// `style={{ paddingLeft: headerInset }}`: on sidebar toggles (and macOS
    /// fullscreen flips) the SAME element's padding tweens, so the title
    /// glides to its new x-position. Route changes SNAP: the tween is killed
    /// by every route transition (holt remounts the keyed header variants —
    /// instant swap, zero horizontal motion).
    /// Where unified-titlebar content (tabs / the settings label) starts: past
    /// the traffic lights + control cluster, riding the fullscreen inset tween.
    pub(super) fn title_bar_content_start(&self) -> f32 {
        let fullscreen = self.fullscreen.unwrap_or(false);
        let is_macos = cfg!(target_os = "macos");
        let cluster = self.eval_tween(
            self.titlebar_tween,
            cluster_buttons_start(is_macos, fullscreen, self.linux_left_caption_count()),
        );
        cluster + CLUSTER_BUTTONS_WIDTH + TITLEBAR_IDENTITY_GAP
    }

    /// The unified window titlebar: chat → the session tab strip; settings →
    /// the section label. Full-width on the glass shell; the traffic lights
    /// and control cluster overlay its left end.
    ///
    /// On Windows this renders as a normal FLOW row at the top of the content
    /// column (the dedicated strip above it owns the drag surface, menus, and
    /// captions): the row carries the navigation cluster — back/forward and
    /// the new-session `+`. The row shares the strip's
    /// `theme.bg` and carries the chrome block's one separator hairline at
    /// its bottom edge, so the two rows read as a single titlebar.
    pub(super) fn render_title_bar(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if cfg!(target_os = "windows") {
            if matches!(self.route, Route::Chat) {
                return self.render_session_title_bar_windows(cx);
            }
            let (bg, border) = {
                let theme = Theme::of(cx);
                (theme.bg, theme.border)
            };
            let row = div()
                .h(px(Theme::TITLEBAR_HEIGHT))
                .w_full()
                .flex_none()
                .flex()
                .items_center()
                .pl(px(Theme::SPACE_SM))
                .pr(px(TITLEBAR_ACTION_EDGE_INSET))
                .bg(bg)
                .border_b_1()
                .border_color(border)
                .child(self.render_windows_nav_cluster(cx));
            return row.into_any_element();
        }
        match self.route {
            Route::Chat => self.render_session_title_bar(cx),
            Route::Settings(_) | Route::Usage | Route::ChatManager | Route::Scheduled => {
                let inner = div()
                    .size_full()
                    .flex()
                    .items_center()
                    .pt(px(Theme::TITLEBAR_TOP_PAD))
                    .pl(px(self.title_bar_content_start()))
                    .pr(px(self.titlebar_right_pad(TITLEBAR_ACTION_EDGE_INSET)));
                let bar = div().h(px(Theme::TITLEBAR_HEIGHT)).flex_none().child(inner);
                self.titlebar_drag_region("settings-header-titlebar", bar, cx)
                    .into_any_element()
            }
        }
    }

    /// The Windows titlebar strip (Kimi-desktop layout): a dedicated band in
    /// normal flow carrying the app identity, the sidebar toggle, and the
    /// File/Edit/View/Help menus, plus the update pill when the engine
    /// offers a release. The native caption buttons still overlay its right
    /// end from the root (`render_windows_caption_controls`); the band
    /// itself is the window's drag surface. `None` off Windows.
    ///
    /// No bottom border here: the session/settings header row directly below
    /// shares this band's `theme.bg` and carries the chrome block's ONE
    /// separator hairline at its own bottom edge, so strip + header read as
    /// a single titlebar instead of two severed bands.
    pub(super) fn render_windows_strip(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !cfg!(target_os = "windows") {
            return None;
        }
        let theme = Theme::of(cx).clone();
        let update_version = self.state.read(cx).update.available.clone();
        let strip = div()
            .h(px(Theme::TITLEBAR_HEIGHT))
            .w_full()
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .pl(px(TITLEBAR_CLUSTER_PAD))
            // The root-level caption overlay owns the right end.
            .pr(px(WINDOWS_CAPTION_WIDTH))
            .bg(theme.bg)
            // The app identity (macOS has the traffic lights here; Linux
            // follows the desktop's own caption layout). No listeners —
            // presses fall through to the strip's drag surface.
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .mr(px(Theme::SPACE_SM))
                    .child(
                        img(crate::app_icon::logo_image())
                            .size(px(16.0))
                            .rounded(px(4.0))
                            .object_fit(gpui::ObjectFit::Contain),
                    )
                    .child(
                        div()
                            .text_size(crate::typography::ui_rems(11.0))
                            .text_color(theme.text_muted)
                            .child("holt"),
                    ),
            )
            .child(window_control_button_with(
                "toggle-sidebar",
                // The glyph morphs with the pane: progress rides the
                // sidebar's own width tween, so the icon and the width share
                // one clock (0-wide collapsed target → closed glyph).
                icons::sidebar_glyph(
                    (self.eval_tween(self.sidebar_tween, self.sidebar_target())
                        / self.settings.sidebar_width.max(1.0))
                    .clamp(0.0, 1.0),
                    false,
                    16.0,
                    theme.text_muted,
                )
                .into_any_element(),
                &theme,
                cx.listener(|this, _, _, cx| this.toggle_sidebar(cx)),
            ))
            .child(div().w(px(6.0)).flex_none())
            .child(self.render_menu_bar(&theme, cx))
            .child(div().flex_1())
            .when_some(update_version, |el, version| {
                let tooltip: SharedString =
                    t!("shell_chrome.update.tooltip_available", version = version).into();
                el.child(
                    div()
                        .id("strip-update")
                        .flex_none()
                        .h(px(22.0))
                        .px(px(10.0))
                        .mr(px(Theme::SPACE_SM))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.0))
                        .rounded_full()
                        .bg(theme.accent)
                        .cursor_pointer()
                        .occlude()
                        .on_mouse_down(MouseButton::Left, |_, window, cx| {
                            window.prevent_default();
                            cx.stop_propagation();
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.update_dialog = true;
                            cx.notify();
                        }))
                        .tooltip(move |_, cx| {
                            cx.new(|_| crate::popover::TextTooltip(tooltip.clone()))
                                .into()
                        })
                        .child(
                            icon(icons::DOWNLOAD_MINIMALISTIC)
                                .size(px(12.0))
                                .text_color(theme.on_accent),
                        )
                        .child(
                            div()
                                .text_size(crate::typography::ui_rems(11.5))
                                .text_color(theme.on_accent)
                                .child(t!("shell_chrome.titlebar.update_pill")),
                        ),
                )
            });
        Some(
            self.titlebar_drag_region("windows-titlebar-strip", strip, cx)
                .into_any_element(),
        )
    }

    /// The Windows navigation cluster at the content header's left — the
    /// back/forward pair and the new-session `+`. These live in the overlay
    /// cluster on macOS/Linux; Windows dropped that overlay for the strip.
    /// The nav menu is the sidebar Settings row's "..." on every platform.
    pub(super) fn render_windows_nav_cluster(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::of(cx).clone();
        let can_back = self.nav.can_back();
        let can_forward = self.nav.can_forward();
        div()
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(TITLEBAR_CONTROL_GAP))
            .child(nav_history_button(
                "nav-back",
                icons::ARROW_LEFT,
                can_back,
                &theme,
                cx.listener(|this, _, _, cx| this.navigate_back(cx)),
            ))
            .child(nav_history_button(
                "nav-forward",
                icons::ARROW_RIGHT,
                can_forward,
                &theme,
                cx.listener(|this, _, _, cx| this.navigate_forward(cx)),
            ))
            // The new-session `+`, on every route.
            .child(
                div()
                    .ml(px(TITLEBAR_GROUP_GAP - TITLEBAR_CONTROL_GAP))
                    .flex_none()
                    .child(window_control_button(
                        "titlebar-new-session",
                        icons::PLUS,
                        &theme,
                        cx.listener(|this, _, _, cx| this.open_new_session(cx)),
                    )),
            )
            .into_any_element()
    }

    /// Make a titlebar strip drag the window — zed's platform-titlebar
    /// pattern (holt's `.drag` region): mark it a [`WindowControlArea::Drag`]
    /// (macOS app-owned titlebar), hand the drag to the compositor once the
    /// pointer moves with the button down, and double-click zooms.
    ///
    /// The strip is GLASS: the transcript scrolls under it, and nothing that
    /// renders behind may feel a press meant for the drag (user report: a
    /// window drag now and then grabbed transcript text). Two shut-outs,
    /// one per listener shape. `block_mouse_except_scroll` (gpui
    /// `BlockMouseExceptScroll`) keeps every hitbox-guarded listener behind
    /// the strip — hover washes, `on_mouse_move`/`on_mouse_up`, buttons
    /// scrolled under it — from counting as hovered, while wheel scrolling
    /// still falls through to the list. The mouse-down's `stop_propagation`
    /// covers the other shape: the markdown selection registers a
    /// position-only `window.on_mouse_event` (`layout.bounds().contains`,
    /// no hitbox), so a click on text lying under the strip — a double-click
    /// above all, which it reads as a word selection — would begin a drag
    /// anchor otherwise. Both shut-outs act on what is painted BEFORE the
    /// strip only: its own children (title, trailing buttons) paint later
    /// and keep their events.
    pub(super) fn titlebar_drag_region(
        &self,
        id: &'static str,
        el: gpui::Div,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        el.id(id)
            .window_control_area(WindowControlArea::Drag)
            .block_mouse_except_scroll()
            .on_mouse_down_out(cx.listener(|this, _, _, _| this.titlebar_should_move = false))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.titlebar_should_move = false),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.titlebar_should_move = true;
                    cx.stop_propagation();
                }),
            )
            // Hand the drag to the compositor only while the button is
            // actually held (`pressed_button` guard): on macOS
            // `start_window_move` runs AppKit's NATIVE drag session
            // (`performWindowDragWithEvent:`), and AppKit resolves a quick
            // second click inside that session as a titlebar double-click —
            // system zoom — natively, beyond gpui's reach. Without the guard a
            // stale `titlebar_should_move` (armed by a down whose bubble was
            // later stopped) would start that session from a mere hover move
            // between the two clicks of a double-click.
            .on_mouse_move(
                cx.listener(|this, event: &gpui::MouseMoveEvent, window, _| {
                    if this.titlebar_should_move && event.pressed_button == Some(MouseButton::Left)
                    {
                        this.titlebar_should_move = false;
                        window.start_window_move();
                    }
                }),
            )
            .on_click(|event, window, _| {
                if event.click_count() == 2 {
                    if cfg!(target_os = "macos") {
                        // Native titlebar double-click action (zoom/minimize
                        // per system preference).
                        window.titlebar_double_click();
                    } else {
                        window.zoom_window();
                    }
                }
            })
    }

    /// The ONE top-left window-control cluster (sidebar toggle + back/forward —
    /// holt window-controls.tsx): rendered once, in a paint-only overlay layer
    /// pinned at the window's top-left, ABOVE the sidebar and headers. The
    /// sidebar width animates *beneath* it, so the buttons keep their element
    /// identity and never move or remount on collapse/expand; only the
    /// fullscreen traffic-light inset tweens (the animated spacer). The
    /// container has no id/listeners — everything between the buttons falls
    /// through to the titlebar drag strips below.
    pub(super) fn render_titlebar_cluster(&mut self, cx: &mut Context<Self>) -> AnyElement {
        // Windows draws the dedicated strip instead: the identity and sidebar
        // toggle live in it (`render_windows_strip`), the navigation cluster
        // in the content header (`render_windows_nav_cluster`).
        if cfg!(target_os = "windows") {
            return div().into_any_element();
        }
        let theme = Theme::of(cx).clone();
        let can_back = self.nav.can_back();
        let can_forward = self.nav.can_forward();
        // The titlebar is the single owner of the new-session action in both
        // sidebar states. It renders on every route — on the new-session
        // canvas a press is a harmless no-op.
        div()
            .absolute()
            .top_0()
            .left_0()
            .h(px(Theme::TITLEBAR_HEIGHT))
            .flex()
            .flex_row()
            .items_center()
            .pt(px(Theme::TITLEBAR_TOP_PAD))
            .px(px(TITLEBAR_CLUSTER_PAD))
            .children(self.titlebar_spacer(TITLEBAR_CLUSTER_PAD))
            // Left-side Linux captions (GNOME `close:…` layouts): the
            // root-level caption overlay owns the buttons; the cluster row
            // just starts past them, at the shared 2px rhythm.
            .children((self.linux_left_caption_count() > 0).then(|| {
                div()
                    .flex_none()
                    .h_full()
                    .w(px(caption_buttons_width(self.linux_left_caption_count())))
            }))
            .child(window_control_button_with(
                "toggle-sidebar",
                // The glyph morphs with the pane: progress rides the sidebar's
                // own width tween, so the icon and the width share one clock
                // (0-wide collapsed target → closed glyph).
                icons::sidebar_glyph(
                    (self.eval_tween(self.sidebar_tween, self.sidebar_target())
                        / self.settings.sidebar_width.max(1.0))
                    .clamp(0.0, 1.0),
                    false,
                    16.0,
                    theme.text_muted,
                )
                .into_any_element(),
                &theme,
                cx.listener(|this, _, _, cx| this.toggle_sidebar(cx)),
            ))
            .child(
                div()
                    .ml(px(TITLEBAR_GROUP_GAP))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(TITLEBAR_CONTROL_GAP))
                    .child(nav_history_button(
                        "nav-back",
                        icons::ARROW_LEFT,
                        can_back,
                        &theme,
                        cx.listener(|this, _, _, cx| this.navigate_back(cx)),
                    ))
                    .child(nav_history_button(
                        "nav-forward",
                        icons::ARROW_RIGHT,
                        can_forward,
                        &theme,
                        cx.listener(|this, _, _, cx| this.navigate_forward(cx)),
                    )),
            )
            // The new-session `+`, on every route.
            .child(
                div()
                    .ml(px(TITLEBAR_GROUP_GAP))
                    .flex_none()
                    .child(window_control_button(
                        "titlebar-new-session",
                        icons::PLUS,
                        &theme,
                        cx.listener(|this, _, _, cx| this.open_new_session(cx)),
                    )),
            )
            .into_any_element()
    }

    /// Where session-titlebar content parks once the sidebar is collapsed:
    /// one group gap past the cluster's last icon (`+`) — the same
    /// icon-to-icon rhythm the cluster uses. The `+` is the cluster's
    /// trailing button, so nothing else occupies the slot.
    pub(super) fn collapsed_content_start(&self) -> f32 {
        let cluster = self.eval_tween(
            self.titlebar_tween,
            cluster_buttons_start(
                cfg!(target_os = "macos"),
                self.fullscreen.unwrap_or(false),
                self.linux_left_caption_count(),
            ),
        );
        cluster + TITLEBAR_CLUSTER_PREFIX + TITLEBAR_GROUP_GAP
    }

    fn selected_external_app(&self) -> ExternalApp {
        self.external_apps
            .iter()
            .copied()
            .find(|app| app.label() == self.settings.external_app)
            .or_else(|| {
                self.external_apps
                    .iter()
                    .copied()
                    .find(|app| *app == ExternalApp::Zed)
            })
            .or_else(|| self.external_apps.first().copied())
            .unwrap_or(ExternalApp::Zed)
    }

    fn close_external_app_menu(&mut self, cx: &mut Context<Self>) {
        if self.external_app_menu.begin_close() {
            popover::reap_popup(cx, |shell: &mut Self| &mut shell.external_app_menu);
            cx.notify();
        }
    }

    fn open_workspace_in(&mut self, app: ExternalApp, cx: &mut Context<Self>) {
        self.settings.external_app = app.label().to_string();
        self.schedule_save(cx);
        self.close_external_app_menu(cx);

        let Some(cwd) = self.state.read(cx).skills_cwd() else {
            self.push_holt_notice(
                HoltNoticeKind::Warning,
                t!("shell_chrome.titlebar.no_workspace_selected").into(),
                cx,
            );
            return;
        };
        let path = std::path::Path::new(&cwd);
        if app == ExternalApp::Finder {
            cx.reveal_path(path);
            return;
        }
        let Some(bundle) = app.bundle_name() else {
            return;
        };
        if let Err(error) = Command::new("open")
            .args(["-a", bundle, "--"])
            .arg(path)
            .spawn()
        {
            self.push_holt_notice(
                HoltNoticeKind::Error,
                t!(
                    "shell_chrome.titlebar.could_not_open_app",
                    app = app.label(),
                    error = error
                )
                .into(),
                cx,
            );
        }
    }

    pub(super) fn render_external_app_picker(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::of(cx).clone();
        let selected = self.selected_external_app();
        let menu_open = self.external_app_menu.is_open();
        let closing = self.external_app_menu.closing_since();
        // The app name is identity (`ExternalApp::label` keys the persisted
        // choice), interpolated into the localized sentence.
        let open_tooltip: SharedString = t!(
            "shell_chrome.titlebar.tooltip_open_workspace_in",
            app = selected.label()
        )
        .into();
        let mut trigger = div()
            .id("open-with-trigger")
            .debug_selector(|| "open-with-trigger".into())
            .h(px(28.0))
            .w(px(50.0))
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .rounded(px(8.0))
            .bg(theme.glass_hover().opacity(0.55))
            .occlude()
            // Left half: open the workspace in the selected app immediately.
            .child(
                div()
                    .id("open-with-open")
                    .w(px(24.0))
                    .h_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_l(px(8.0))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.glass_hover()))
                    .on_mouse_down(gpui::MouseButton::Left, |_, window, _| {
                        window.prevent_default();
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.open_workspace_in(selected, cx);
                    }))
                    .tooltip(move |_, cx| {
                        cx.new(|_| crate::popover::TextTooltip(open_tooltip.clone()))
                            .into()
                    })
                    .child(
                        img(selected.icon(theme.appearance))
                            .size(px(16.0))
                            .flex_none(),
                    ),
            )
            .child(
                div()
                    .w(px(1.0))
                    .h(px(18.0))
                    .bg(crate::theme::hairline(0.08)),
            )
            // Right half: toggle the app-picker menu.
            .child(
                div()
                    .id("open-with-menu")
                    .flex_1()
                    .h_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_r(px(8.0))
                    .cursor_pointer()
                    .when(menu_open, |el| el.bg(theme.glass_hover()))
                    .hover(|style| style.bg(theme.glass_hover()))
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(|this, _, window, _| {
                            window.prevent_default();
                            this.external_app_menu.note_trigger_press();
                        }),
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        if this.external_app_menu.take_press_was_open() {
                            this.close_external_app_menu(cx);
                        } else {
                            this.external_app_menu.open(this.selected_external_app());
                            cx.notify();
                        }
                    }))
                    .child(
                        icon(icons::ALT_ARROW_DOWN)
                            .size(px(14.0))
                            .text_color(theme.text_muted),
                    ),
            );

        if menu_open || self.external_app_menu.is_closing() {
            let options = self.external_apps.clone();
            let menu = popover::popover_card(&theme)
                .w(px(220.0))
                .on_mouse_down_out(cx.listener(|this, _, _, cx| this.close_external_app_menu(cx)))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .children(options.into_iter().map(|app| {
                            let active = app == selected;
                            popover::menu_row(&theme, active, format!("open-with-{app:?}"))
                                .id(format!("open-with-{app:?}-row"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_workspace_in(app, cx);
                                }))
                                .child(img(app.icon(theme.appearance)).size(px(16.0)).flex_none())
                                .child(SharedString::from(app.label()))
                                .child(div().flex_1())
                                .when(active, |row| {
                                    row.child(
                                        icon(icons::CHECK)
                                            .size(px(14.0))
                                            .text_color(theme.text_muted),
                                    )
                                })
                        })),
                )
                .into_any_element();
            trigger = trigger.relative().child(popover::anchored_menu_below_gap(
                "open-with-menu",
                menu,
                closing,
                8.0,
            ));
        }
        trigger.into_any_element()
    }

    /// Native Windows caption controls integrated into Holt's unified
    /// titlebar. `WindowControlArea` maps these hit targets to HTMINBUTTON,
    /// HTMAXBUTTON, and HTCLOSE, so Windows owns their behavior (including
    /// Snap Layouts) while GPUI renders the system Segoe caption glyphs.
    pub(super) fn render_windows_caption_controls(
        &self,
        window: &Window,
        cx: &App,
    ) -> Option<AnyElement> {
        if !cfg!(target_os = "windows") {
            return None;
        }

        let theme = Theme::of(cx);
        let active = window.is_window_active();
        let (maximize_id, maximize_glyph) = if window.is_maximized() {
            ("window-restore", "\u{e923}")
        } else {
            ("window-maximize", "\u{e922}")
        };
        Some(
            div()
                .id("windows-window-controls")
                .absolute()
                .top_0()
                .right_0()
                .flex()
                .flex_row()
                // Segoe MDL2 Assets ships on both Windows 10 and 11 and holds
                // the same Chrome* caption codepoints; Segoe Fluent Icons is
                // Windows-11-only, and gpui's per-glyph fallback cannot save a
                // primary family that does not resolve at all.
                .font_family("Segoe MDL2 Assets")
                .child(windows_caption_button(
                    "window-minimize",
                    "\u{e921}",
                    WindowControlArea::Min,
                    theme,
                    active,
                    false,
                ))
                .child(windows_caption_button(
                    maximize_id,
                    maximize_glyph,
                    WindowControlArea::Max,
                    theme,
                    active,
                    false,
                ))
                .child(windows_caption_button(
                    "window-close",
                    "\u{e8bb}",
                    WindowControlArea::Close,
                    theme,
                    active,
                    true,
                ))
                .into_any_element(),
        )
    }

    /// Which caption buttons holt itself must draw on Linux: under
    /// client-side decorations (the Wayland default) nobody else will —
    /// without these the window has NO minimize/maximize/close at all.
    /// Server-side decorations (X11 WMs, KDE with SSD) already draw real
    /// buttons, so `None` there. The desktop's layout (GNOME's
    /// `button-layout` gsetting via `cx.button_layout()`) decides side and
    /// order — min/max/close on the right by default; controls the
    /// compositor can't do (e.g. minimize on some Wayland compositors) drop
    /// out, close always stays.
    #[cfg(target_os = "linux")]
    pub(super) fn resolve_linux_captions(
        window: &Window,
        cx: &App,
    ) -> Option<gpui::WindowButtonLayout> {
        use gpui::{MAX_BUTTONS_PER_SIDE, WindowButton, WindowButtonLayout};
        if !matches!(
            window.window_decorations(),
            gpui::Decorations::Client { .. }
        ) {
            return None;
        }
        let layout = cx
            .button_layout()
            .unwrap_or_else(WindowButtonLayout::linux_default);
        let supported = window.window_controls();
        let filter_side = |side: [Option<WindowButton>; MAX_BUTTONS_PER_SIDE]| {
            let mut out = [None; MAX_BUTTONS_PER_SIDE];
            let mut i = 0;
            for button in side.into_iter().flatten() {
                let keep = match button {
                    WindowButton::Minimize => supported.minimize,
                    WindowButton::Maximize => supported.maximize,
                    WindowButton::Close => true,
                };
                if keep {
                    out[i] = Some(button);
                    i += 1;
                }
            }
            out
        };
        let layout = WindowButtonLayout {
            left: filter_side(layout.left),
            right: filter_side(layout.right),
        };
        (layout.left[0].is_some() || layout.right[0].is_some()).then_some(layout)
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn resolve_linux_captions(
        _window: &Window,
        _cx: &App,
    ) -> Option<gpui::WindowButtonLayout> {
        None
    }

    pub(super) fn linux_left_caption_count(&self) -> usize {
        self.linux_captions
            .map_or(0, |l| l.left.iter().flatten().count())
    }

    pub(super) fn linux_right_caption_count(&self) -> usize {
        self.linux_captions
            .map_or(0, |l| l.right.iter().flatten().count())
    }

    /// Right padding titlebar content needs to clear the platform's caption
    /// controls (native Windows cluster / holt-drawn Linux buttons).
    pub(super) fn titlebar_right_pad(&self, base: f32) -> f32 {
        titlebar_right_padding(
            cfg!(target_os = "windows"),
            self.linux_right_caption_count(),
            base,
        )
    }

    /// Holt-drawn Linux caption controls, one overlay per populated side.
    /// Shell-level chrome like the Windows cluster: mounted at the root so
    /// they stay above the splash and the error gate.
    pub(super) fn render_linux_caption_controls(
        &self,
        window: &Window,
        cx: &App,
    ) -> Vec<AnyElement> {
        let Some(layout) = self.linux_captions else {
            return Vec::new();
        };
        let theme = Theme::of(cx);
        let is_maximized = window.is_maximized();
        // Ids can be per-button (not per-side): the layout parser dedups, so
        // a button never appears on both sides at once.
        let strip = |buttons: &[Option<gpui::WindowButton>]| {
            div()
                .absolute()
                .top_0()
                .h(px(Theme::TITLEBAR_HEIGHT))
                .flex()
                .flex_row()
                .items_center()
                .pt(px(Theme::TITLEBAR_TOP_PAD))
                .gap(px(2.0))
                .px(px(10.0))
                .children(buttons.iter().flatten().map(|button| {
                    match button {
                        gpui::WindowButton::Minimize => linux_caption_button(
                            "window-minimize",
                            icons::WINDOW_MINIMIZE,
                            false,
                            theme,
                            |_, window, _| window.minimize_window(),
                        )
                        .into_any_element(),
                        gpui::WindowButton::Maximize => {
                            let (id, icon_path) = if is_maximized {
                                ("window-restore", icons::WINDOW_RESTORE)
                            } else {
                                ("window-maximize", icons::WINDOW_MAXIMIZE)
                            };
                            linux_caption_button(id, icon_path, false, theme, |_, window, _| {
                                window.zoom_window()
                            })
                            .into_any_element()
                        }
                        gpui::WindowButton::Close => linux_caption_button(
                            "window-close",
                            icons::CLOSE,
                            true,
                            theme,
                            |_, window, _| window.remove_window(),
                        )
                        .into_any_element(),
                    }
                }))
        };
        let mut out = Vec::new();
        if layout.left[0].is_some() {
            out.push(strip(&layout.left).left_0().into_any_element());
        }
        if layout.right[0].is_some() {
            out.push(strip(&layout.right).right_0().into_any_element());
        }
        out
    }
}

/// The gate's faint grid backdrop (holt styles.css `.bg-grid`):
/// 44px hairlines at white 3.5%, with the radial mask approximated by edge
/// gradients back into the page background (gpui has no mask-image).
pub(super) fn grid_backdrop(theme: &Theme) -> AnyElement {
    let line = crate::theme::hairline(0.035);
    let bg = theme.bg;
    const STEP: f32 = 44.0;
    const SPAN: f32 = 2640.0;
    let verticals = (1..(SPAN / STEP) as usize).map(|i| {
        div()
            .absolute()
            .left(px(i as f32 * STEP))
            .top_0()
            .bottom_0()
            .w(px(1.0))
            .bg(line)
    });
    let horizontals = (1..((SPAN * 0.75) / STEP) as usize).map(|i| {
        div()
            .absolute()
            .top(px(i as f32 * STEP))
            .left_0()
            .right_0()
            .h(px(1.0))
            .bg(line)
    });
    div()
        .absolute()
        .inset_0()
        .overflow_hidden()
        .children(verticals)
        .children(horizontals)
        // Mask approximation: fade the grid back into the background toward
        // the window edges (the original masks to an ellipse at 50% / 40%).
        .child(
            div()
                .absolute()
                .top_0()
                .left_0()
                .right_0()
                .h(px(120.0))
                .bg(gpui::linear_gradient(
                    180.0,
                    gpui::linear_color_stop(bg, 0.0),
                    gpui::linear_color_stop(bg.opacity(0.0), 1.0),
                )),
        )
        .child(
            div()
                .absolute()
                .bottom_0()
                .left_0()
                .right_0()
                .h(px(260.0))
                .bg(gpui::linear_gradient(
                    0.0,
                    gpui::linear_color_stop(bg, 0.0),
                    gpui::linear_color_stop(bg.opacity(0.0), 1.0),
                )),
        )
        .child(
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .left_0()
                .w(px(200.0))
                .bg(gpui::linear_gradient(
                    90.0,
                    gpui::linear_color_stop(bg, 0.0),
                    gpui::linear_color_stop(bg.opacity(0.0), 1.0),
                )),
        )
        .child(
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .right_0()
                .w(px(200.0))
                .bg(gpui::linear_gradient(
                    270.0,
                    gpui::linear_color_stop(bg, 0.0),
                    gpui::linear_color_stop(bg.opacity(0.0), 1.0),
                )),
        )
        .into_any_element()
}

/// A size-6 icon button for the titlebar strip (holt window-controls.tsx:
/// `grid size-6 place-items-center rounded-md text-muted-foreground`).
/// Returns the concrete element so callers can chain route washes/tooltips.
fn window_control_button(
    id: &'static str,
    icon_path: &'static str,
    theme: &Theme,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    window_control_button_with(
        id,
        icon(icon_path)
            .size(px(16.0))
            .text_color(theme.text_muted)
            .into_any_element(),
        theme,
        on_click,
    )
}

/// [`window_control_button`] with a caller-built glyph (e.g. the morphing
/// [`icons::sidebar_glyph`]) instead of an embedded SVG path.
fn window_control_button_with(
    id: &'static str,
    content: AnyElement,
    theme: &Theme,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    let fade_key = format!("window-control-{id}");
    div()
        .id(id)
        .debug_selector(move || id.into())
        .size(px(24.0))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(6.0))
        .cursor_pointer()
        // holt window-controls.tsx: `transition-colors` — the wash fades.
        .bg(motion::hover_blend(
            &fade_key,
            theme.glass_hover().opacity(0.0),
            theme.glass_hover(),
        ))
        .on_hover(motion::hover_listener(fade_key))
        // Buttons in/over a titlebar drag strip must be EXCLUDED from the
        // strip's event surface entirely. `.occlude()` (gpui
        // `HitboxBehavior::BlockMouse`) makes the window hit-test STOP at the
        // button, so every `is_hovered`-guarded strip listener — the
        // mouse-down that arms the drag, the mouse-move that hands AppKit a
        // native drag session (`performWindowDragWithEvent:`, whose second
        // quick click zooms NATIVELY on macOS), and the `click_count == 2`
        // zoom handler — never fires with the pointer over a button. It also
        // removes the button's rect from the native Drag control-area
        // hit-test on Windows/Linux. The click-level stop_propagation is
        // zed's ButtonLike belt on top. Double-click on EMPTY strip space
        // still zooms — nothing occludes it there. The mouse-down's own
        // stop_propagation is for what renders BEHIND the strip: the
        // transcript's markdown selection listens by position only (no
        // hitbox, so `occlude` cannot reach it), and a press over a button
        // with text scrolled under it — a double-click above all, which it
        // reads as a word selection — would begin a selection there.
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, window, cx| {
            window.prevent_default();
            cx.stop_propagation();
        })
        .on_click(move |event, window, cx| {
            cx.stop_propagation();
            on_click(event, window, cx)
        })
        .child(content)
}

// Native Windows caption metrics (WinUI / Win32): 46px-wide buttons, 32px
// tall, flush with the window's top-right corner. The remaining strip of the
// 38px titlebar below them stays drag surface.
const WINDOWS_CAPTION_BUTTON_WIDTH: f32 = 46.0;
const WINDOWS_CAPTION_HEIGHT: f32 = 32.0;
const WINDOWS_CAPTION_WIDTH: f32 = WINDOWS_CAPTION_BUTTON_WIDTH * 3.0;

/// Right padding for titlebar content: past the native Windows caption
/// cluster, or past holt's own Linux caption buttons (10px edge inset +
/// the button row) when the layout puts any on the right.
fn titlebar_right_padding(is_windows: bool, linux_right_captions: usize, base: f32) -> f32 {
    base + if is_windows {
        WINDOWS_CAPTION_WIDTH
    } else if linux_right_captions > 0 {
        10.0 + caption_buttons_width(linux_right_captions)
    } else {
        0.0
    }
}

/// A Windows-owned caption target at native metrics (46×32) using the system
/// Segoe glyphs and native non-client hit-test areas as GPUI/Zed's platform
/// titlebar. `active` follows `Window::is_window_active`: like the native
/// caption row, the glyphs dim while the window is in the background.
fn windows_caption_button(
    id: &'static str,
    glyph: &'static str,
    area: WindowControlArea,
    theme: &Theme,
    active: bool,
    close: bool,
) -> impl IntoElement {
    let fg = if active { theme.text } else { theme.text_muted };
    let (hover_bg, hover_fg, active_bg, active_fg) = if close {
        let red: gpui::Hsla = gpui::rgb(0xe81123).into();
        // Native pressed state: a darker red, not a fade of the hover red.
        let pressed: gpui::Hsla = gpui::rgb(0xc42b1c).into();
        (red, gpui::white(), pressed, gpui::white())
    } else {
        (
            theme.glass_hover(),
            fg,
            theme.glass_hover().opacity(0.7),
            fg,
        )
    };
    div()
        .id(id)
        .w(px(WINDOWS_CAPTION_BUTTON_WIDTH))
        .h(px(WINDOWS_CAPTION_HEIGHT))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .text_size(crate::typography::ui_rems(10.0))
        .text_color(fg)
        .hover(move |style| style.bg(hover_bg).text_color(hover_fg))
        .active(move |style| style.bg(active_bg).text_color(active_fg))
        .occlude()
        .window_control_area(area)
        .child(glyph)
}

/// A Linux caption button in holt's own cluster style (24px, rounded-6,
/// 16px linear icon). gpui's `WindowControlArea` hit-testing is inert on
/// Linux, so unlike the Windows cluster these carry explicit click handlers
/// (`minimize_window` / `zoom_window` / `remove_window`), the same calls
/// zed's Linux titlebar makes. `occlude` + `prevent_default` keep them out
/// of the drag strip's event surface (see [`window_control_button`]).
fn linux_caption_button(
    id: &'static str,
    icon_path: &'static str,
    close: bool,
    theme: &Theme,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let (muted, hover_bg, hover_fg) = if close {
        let red: gpui::Hsla = gpui::rgb(0xe81123).into();
        (theme.text_muted, red, gpui::white())
    } else {
        (theme.text_muted, theme.glass_hover(), theme.text)
    };
    div()
        .id(id)
        // gpui svgs don't inherit the div's text color — recolor the glyph
        // on hover through the group instead (zed's WindowControl idiom).
        .group("linux-caption-button")
        .size(px(24.0))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(6.0))
        .cursor_pointer()
        .hover(move |style| style.bg(hover_bg))
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, window, cx| {
            window.prevent_default();
            cx.stop_propagation();
        })
        .on_click(move |event, window, cx| {
            cx.stop_propagation();
            on_click(event, window, cx)
        })
        .child(
            icon(icon_path)
                .size(px(16.0))
                .text_color(muted)
                .group_hover("linux-caption-button", move |style| {
                    style.text_color(hover_fg)
                }),
        )
}

/// A titlebar history button (holt window-controls.tsx): enabled it is a
/// normal window-control button; disabled it dims to 35% opacity and ignores
/// the pointer (`disabled:pointer-events-none disabled:opacity-35`).
fn nav_history_button(
    id: &'static str,
    icon_path: &'static str,
    enabled: bool,
    theme: &Theme,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    if !enabled {
        return div()
            .size(px(24.0))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            // Even disabled it reads as a control — occlude so double-clicks
            // on it don't fall through to the titlebar strip's zoom handler.
            .occlude()
            .child(
                icon(icon_path)
                    .size(px(16.0))
                    .text_color(theme.text_muted.opacity(0.35)),
            )
            .into_any_element();
    }
    window_control_button(id, icon_path, theme, on_click).into_any_element()
}

/// A size-7 icon button for the main-panel header (holt __root.tsx:
/// `grid size-7 place-items-center rounded-md text-muted-foreground`).
pub(super) fn header_icon_button(
    id: &'static str,
    icon_path: &'static str,
    theme: &Theme,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    header_icon_button_with(
        id,
        icon(icon_path)
            .size(px(16.0))
            .text_color(theme.text_muted)
            .into_any_element(),
        theme,
        on_click,
    )
}

/// [`header_icon_button`] with a caller-built glyph (e.g. the morphing
/// [`icons::sidebar_glyph`]) instead of an embedded SVG path.
pub(super) fn header_icon_button_with(
    id: &'static str,
    content: AnyElement,
    // Kept for signature symmetry with [`header_icon_button`]; the hover wash
    // is theme-free (`crate::theme::wash`).
    _theme: &Theme,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    let fade_key = format!("header-icon-{id}");
    div()
        .id(id)
        .size(px(28.0))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(6.0))
        .cursor_pointer()
        // holt __root.tsx header buttons: `transition-colors`.
        .bg(motion::hover_blend(
            &fade_key,
            crate::theme::wash(0.0),
            crate::theme::wash(0.11),
        ))
        .on_hover(motion::hover_listener(fade_key))
        // Same occlusion + click-swallowing as [`window_control_button`]: this
        // button sits inside the chat header's titlebar drag region, so its
        // rect must be carved out of the strip's drag/double-click surface.
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, window, cx| {
            window.prevent_default();
            cx.stop_propagation();
        })
        .on_click(move |event, window, cx| {
            cx.stop_propagation();
            on_click(event, window, cx)
        })
        .child(content)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The transcript scrolls UNDER the glass titlebar, so a press meant for
    /// the drag strip lands on whatever text sits behind it (user report:
    /// starting a window drag sometimes grabbed transcript text). Two
    /// listener shapes live behind the strip — hitbox-guarded Interactivity
    /// listeners and the markdown selection's position-only
    /// `window.on_mouse_event` — and the strip must shut out both while
    /// still arming its own drag and passing clicks to its own buttons.
    struct DragHarness {
        shell: Entity<Shell>,
        behind: std::rc::Rc<std::cell::Cell<usize>>,
        global: std::rc::Rc<std::cell::Cell<usize>>,
        clicks: std::rc::Rc<std::cell::Cell<usize>>,
        _observe: Subscription,
    }

    impl Render for DragHarness {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let behind = self.behind.clone();
            let behind_el = div()
                .id("behind")
                .w_full()
                .h(px(Theme::TITLEBAR_HEIGHT))
                .on_mouse_down(MouseButton::Left, move |_, _, _| {
                    behind.set(behind.get() + 1)
                });
            let global = self.global.clone();
            let probe = gpui::canvas(
                |_, _, _| (),
                move |_, _, window, _| {
                    window.on_mouse_event(move |event: &MouseDownEvent, phase, _, _| {
                        if phase == gpui::DispatchPhase::Bubble
                            && event.button == MouseButton::Left
                            && event.position.y < px(Theme::TITLEBAR_HEIGHT)
                        {
                            global.set(global.get() + 1);
                        }
                    });
                },
            )
            .absolute()
            .size_full();
            // A real titlebar button INSIDE the strip (the trailing controls'
            // builder): `occlude()` keeps the strip's own listeners off it,
            // so its click is its own.
            let clicks = self.clicks.clone();
            let button = header_icon_button_with(
                "strip-button",
                icons::CLOSE_CIRCLE.into_any_element(),
                &Theme::default(),
                move |_, _, cx| {
                    cx.stop_propagation();
                    clicks.set(clicks.get() + 1);
                },
            )
            .debug_selector(|| "strip-button".into());
            let strip = self.shell.update(cx, |shell, cx| {
                shell.titlebar_drag_region(
                    "probe-strip",
                    div()
                        .h(px(Theme::TITLEBAR_HEIGHT))
                        .w_full()
                        .flex()
                        .items_center()
                        .pl(px(8.0))
                        .child(button),
                    cx,
                )
            });
            div()
                .size_full()
                .child(behind_el)
                .child(probe)
                .child(div().absolute().top_0().left_0().right_0().child(strip))
        }
    }

    #[gpui::test]
    fn titlebar_drag_region_shuts_out_what_renders_behind_it(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| cx.set_global(Theme::default()));
        let dir = tempfile::tempdir().unwrap();
        cx.update(|cx| crate::settings::init(UiSettings::default(), dir.path(), cx));
        let state = cx.new(|_| AppState::new());
        let shell = cx.new(|cx| {
            Shell::new(
                state,
                EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            )
        });
        let behind = std::rc::Rc::new(std::cell::Cell::new(0));
        let global = std::rc::Rc::new(std::cell::Cell::new(0));
        let clicks = std::rc::Rc::new(std::cell::Cell::new(0));
        let (_, cx) = cx.add_window_view(|_, cx| {
            let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
            DragHarness {
                shell: shell.clone(),
                behind: behind.clone(),
                global: global.clone(),
                clicks: clicks.clone(),
                _observe,
            }
        });
        cx.run_until_parked();

        // Empty strip space: a press arms the drag and nothing behind feels it.
        let over_text = gpui::point(px(400.0), px(Theme::TITLEBAR_HEIGHT / 2.0));
        cx.simulate_mouse_down(over_text, MouseButton::Left, Default::default());
        cx.run_until_parked();
        assert_eq!(
            behind.get(),
            0,
            "a hitbox listener behind the strip sees no press"
        );
        assert_eq!(
            global.get(),
            0,
            "a position-only listener behind the strip (the markdown selection's shape) sees no press"
        );
        shell.read_with(cx, |shell, _| {
            assert!(shell.titlebar_should_move, "the press still arms the drag")
        });
        cx.simulate_mouse_up(over_text, MouseButton::Left, Default::default());
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| assert!(!shell.titlebar_should_move));

        // A button inside the strip keeps its click, and still nothing behind
        // feels it.
        let button = cx
            .debug_bounds("strip-button")
            .expect("the strip's button")
            .center();
        cx.simulate_click(button, Default::default());
        cx.run_until_parked();
        assert_eq!(clicks.get(), 1, "the strip's own button still clicks");
        assert_eq!(behind.get(), 0);
        assert_eq!(global.get(), 0);
        shell.read_with(cx, |shell, _| assert!(!shell.titlebar_should_move));
    }

    #[test]
    fn titlebar_cluster_matches_holt_window_controls() {
        // holt window-controls.tsx: `left: fullscreen ? 12 : 88` — the
        // cluster clears the {14,15} traffic lights, and reclaims the inset
        // when fullscreen hides them.
        assert_eq!(titlebar_cluster_start(false), 88.0);
        assert_eq!(titlebar_cluster_start(true), 12.0);
        assert_eq!(TITLEBAR_CONTROL_GAP, 2.0);
        assert_eq!(TITLEBAR_GROUP_GAP, Theme::SPACE_SM);
        assert_eq!(TITLEBAR_IDENTITY_GAP, Theme::SPACE_MD);
        assert_eq!(CLUSTER_BUTTONS_WIDTH, 82.0);
        assert_eq!(TITLEBAR_ACTION_SLOT_WIDTH, 32.0);
        assert_eq!(TITLEBAR_ACTION_EDGE_INSET, 6.0);
    }

    #[test]
    fn titlebar_spacer_selects_per_platform_and_fullscreen() {
        // macOS, lights visible: the spacer fills up to the 88px cluster
        // start; fullscreen animates that start to 12 (clamped at zero when
        // the strip's own padding already exceeds it). The clock source is
        // `titlebar_cluster_start`, the tween target in the render path.
        let macos_visible = titlebar_cluster_start(false);
        let macos_fullscreen = titlebar_cluster_start(true);
        assert_eq!((macos_visible, macos_fullscreen), (88.0, 12.0));
        assert_eq!(titlebar_spacer_width(macos_visible, 10.0), 78.0);
        assert_eq!(titlebar_spacer_width(macos_visible, 12.0), 76.0);
        assert_eq!(titlebar_spacer_width(macos_visible, 26.0), 62.0);
        assert_eq!(titlebar_spacer_width(macos_fullscreen, 10.0), 2.0);
        assert_eq!(titlebar_spacer_width(macos_fullscreen, 26.0), 0.0);
        // Linux / Windows render no spacer at all (`titlebar_spacer` returns
        // `None`), so the helper is never reached there.
        assert_eq!(
            TITLEBAR_CLUSTER_PAD + titlebar_spacer_width(macos_visible, TITLEBAR_CLUSTER_PAD),
            titlebar_cluster_start(false),
            "the rendered row padding and spacer must land on the declared cluster start"
        );
    }

    #[test]
    fn windows_caption_controls_reserve_titlebar_space() {
        // Native 46px × 3 = 138px caption row.
        assert_eq!(titlebar_right_padding(true, 0, 16.0), 154.0);
        assert_eq!(titlebar_right_padding(false, 0, 16.0), 16.0);
    }

    #[test]
    fn linux_caption_controls_reserve_titlebar_space() {
        // 24px buttons on the cluster's 2px rhythm.
        assert_eq!(caption_buttons_width(0), 0.0);
        assert_eq!(caption_buttons_width(1), 24.0);
        assert_eq!(caption_buttons_width(3), 76.0);
        // Right-side captions (the Linux default: minimize,maximize,close):
        // content pads past the 10px edge inset + the button row.
        assert_eq!(titlebar_right_padding(false, 3, 16.0), 16.0 + 10.0 + 76.0);
        // GNOME-vanilla ":close" — a single right button.
        assert_eq!(titlebar_right_padding(false, 1, 16.0), 16.0 + 10.0 + 24.0);
        // Left-side captions ("close:…" layouts) shift the app cluster right
        // by the button row + one 2px gap.
        assert_eq!(cluster_buttons_start(false, false, 0), 10.0);
        assert_eq!(cluster_buttons_start(false, false, 1), 10.0 + 24.0 + 2.0);
        assert_eq!(cluster_buttons_start(false, false, 3), 10.0 + 76.0 + 2.0);
        // macOS ignores the Linux caption count entirely.
        assert_eq!(cluster_buttons_start(true, false, 3), 88.0);
    }
}
