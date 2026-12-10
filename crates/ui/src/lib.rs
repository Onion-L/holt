//! holt-ui — the gpui viewport. Shell, sidebar, conversation, composer, terminal,
//! diff pane.
//!
//! Design: topology in ARCHITECTURE.md; the animation catalog in [`motion`];
//! markdown streaming and virtualization in [`markdown`].
//!
//! - [`theme`] — two appearances over one token set, a gpui Global;
//! - [`motion`] — the holt animation catalog over gpui `Animation` + cubic-bezier;
//! - [`state`] — `AppState` entity + [`state::EngineHandle`], the one place the UI
//!   assembles the in-process engine;
//! - [`settings`] — the UI's device preferences (`ui-settings.json`);
//! - [`shell`] — navigation rail, sidebar, main panel, right pane;
//! - [`loaders`] — holt pulse loader, gradient spinner, and the busy ring.

// Disk writes are the engine's (ARCHITECTURE.md, hard boundary 4); the only
// exceptions are the three UI-owned preference files, each behind an explicit
// `#[allow]`. `clippy.toml` beside this file lists the APIs; tests are exempt.
#![cfg_attr(test, allow(clippy::disallowed_methods))]

mod app_icon;
pub mod app_menus;
pub mod appearance;
pub mod attachments;
pub mod badges;
pub mod change_requests;
pub mod changes;
pub mod chat_backdrop;
pub mod chat_manager;
mod chat_usage;
pub mod comments;
pub mod composer;
pub mod file_dialog;
pub mod file_icons;
pub mod files;
pub mod git_panel;
pub mod goal;
pub mod history;
pub mod i18n;
pub mod icons;
pub mod image_viewer;
pub mod images;
mod keybinding;
mod layer;
pub mod links;
pub mod loaders;
pub mod markdown;
pub mod motion;
pub mod notifications;
pub mod path_refs;
pub mod pickers;
pub mod popover;
pub mod provider_logos;
pub mod rail;
mod rewind;
pub mod scheduled;
pub mod settings;
pub mod shell;
pub mod space_labels;
pub mod state;
pub mod syntax_cache;
pub mod terminal;
pub mod theme;
pub mod theme_library;
mod token_display;
mod tokio_bridge;
pub mod transcript;
pub mod turn_review;
pub mod typography;
mod watch_coordinator;
mod workflow;
mod workflow_graph;

/// The engine's own test fixture, included once for the UI tests that
/// drive a real engine end to end (the usage status line, the fetch
/// dialog) instead of a fake behind the typed-RPC contract.
#[cfg(test)]
#[path = "../../engine/tests/all/common/mod.rs"]
mod engine_fixture;

use std::path::PathBuf;

use futures::StreamExt as _;
use gpui::{
    AnyWindowHandle, App, AppContext as _, Bounds, Result, Task, TitlebarOptions, WindowBounds,
    WindowHandle, WindowOptions, px, size,
};

pub use holt_proto::ProviderId;
pub use state::EngineBootConfig;

// The string catalog: compiles every `locales/**` yml into the binary and
// generates the `t!` backing (`crate::_rust_i18n_t`), which hard-codes the
// crate root — this call cannot move into a submodule. `en-US` is both the
// source language and the compile-time fallback; `build.rs` re-runs the
// build when a catalog file changes.
rust_i18n::i18n!("locales", fallback = "en-US");

/// Everything the headed binary passes in (config/env resolution lives in
/// `apps/holt`, not here).
#[derive(Debug, Clone)]
pub struct UiConfig {
    /// Data directory — engine stores + `ui-settings.json`.
    pub data_dir: PathBuf,
    /// Conversation URL passed by the OS on a cold launch.
    pub initial_url: Option<String>,
}

impl UiConfig {
    fn boot(&self) -> EngineBootConfig {
        EngineBootConfig {
            data_dir: self.data_dir.clone(),
        }
    }
}

/// What a dock-icon reopen needs to rebuild the main window after ⌘W closed it
/// (macOS keeps the process alive with just the menu bar, like zed).
struct ReopenState {
    state: gpui::Entity<state::AppState>,
    boot: EngineBootConfig,
    /// An open started but its window has not appeared yet: `open_window`
    /// returns a task, and the window joins `cx.windows()` only when that
    /// task runs. Every reopen source reads this marker before opening, so
    /// two sources landing in that same scheduling gap — a double Dock
    /// click, a notification click racing a Dock click — do not each pass
    /// the `windows().is_empty()` check and open two main windows. The boot
    /// open sets it too: a Dock reopen delivered while the boot window is
    /// still building reads the same marker.
    open_in_flight: bool,
}

impl gpui::Global for ReopenState {}

/// Run the headed app: tokio bridge up, engine bootstrap kicked off (probe →
/// connect-or-embed), a restored-size main window (min 900×600) with
/// [`shell::Shell`] as the root view and engine connection gate.
pub fn run_app(config: UiConfig) {
    let app = gpui::platform::application().with_assets(icons::Assets);
    let (url_tx, mut url_rx) = futures::channel::mpsc::unbounded::<String>();
    let callback_tx = url_tx.clone();
    app.on_open_urls(move |urls| {
        for url in urls {
            let _ = callback_tx.unbounded_send(url);
        }
    });
    if let Some(url) = config.initial_url.clone() {
        let _ = url_tx.unbounded_send(url);
    }
    // Dock-icon click with no window (⌘W closed it): rebuild the main window
    // around the still-running engine — zed does the same via `on_reopen`
    // (crates/zed/src/main.rs `app.on_reopen`).
    app.on_reopen(|cx| {
        if let Some(open) = reopen_main_window(cx) {
            open.detach();
        }
    });
    app.run(move |cx: &mut App| {
        gpui::init(cx);
        // Dock/⌘-Tab icon before the first frame paints.
        app_icon::install();
        tokio_bridge::init(cx);
        // Application identity before any window opens or notification posts
        // (platforms that can't identify the process stay silent otherwise).
        cx.set_app_identity(notifications::APP_IDENTITY, notifications::APP_DISPLAY_NAME);
        let data_dir = config.boot().data_dir.clone();
        let ui_settings = settings::UiSettings::load(&data_dir);
        settings::init(ui_settings.clone(), data_dir.clone(), cx);
        // Interface language before any menu or view is built (typography
        // next, then menus below) — the first native menu and the first
        // frame are already localized. Resolves the follow-OS default once
        // and never writes it back.
        i18n::init(ui_settings.interface_language.clone(), cx);
        let font_availability = typography::register_fonts(cx);
        // Typography first: theme installation reads the effective family, so
        // the first frame has the final font and palette without a flash.
        typography::init(
            ui_settings.ui_font_family.clone(),
            ui_settings.ui_font_size,
            font_availability,
            cx,
        );
        theme_library::init(data_dir.clone(), cx);
        appearance::init(
            ui_settings.appearance,
            ui_settings.theme_selection,
            ui_settings.accent,
            ui_settings.surface,
            cx,
        );
        composer::init(cx);
        files::editor::init(cx);
        terminal::panel::init(cx);
        app_menus::init(cx);
        cx.register_url_scheme("holt").detach();

        let state = cx.new(|_| state::AppState::new());
        // Application-scoped Turn completion notifications: the controller
        // owns the terminal-event subscription and the response handler for
        // the process lifetime, independent of any window.
        notifications::install(state.clone(), cx);
        // Notification clicks with no open window rebuild the same main
        // window the dock reopen path uses.
        notifications::set_main_window_provider(reopen_main_window, cx);
        terminal::lifecycle::init(state.clone(), cx);
        let url_state = state.clone();
        cx.spawn(async move |cx| {
            while let Some(url) = url_rx.next().await {
                url_state.update(cx, |state, cx| state.open_deep_link(&url, cx));
            }
        })
        .detach();
        state::AppState::bootstrap(state.clone(), config.boot(), cx);

        // Graceful teardown: the in-process engine drains live runs and flushes
        // doc snapshots before the process exits.
        let quit_state = state.clone();
        cx.on_app_quit(move |cx| {
            settings::flush(cx);
            let shutdown = quit_state.read(cx).engine().cloned().map(|handle| {
                tokio_bridge::Tokio::spawn(cx, async move { handle.shutdown().await })
            });
            async move {
                if let Some(task) = shutdown {
                    let _ = task.await;
                }
            }
        })
        .detach();

        cx.set_global(ReopenState {
            state: state.clone(),
            boot: config.boot(),
            open_in_flight: false,
        });
        let open = open_main_window(state, config.boot(), cx);
        cx.spawn(async move |cx| {
            let _window = open.await.expect("failed to open window");
            // Native menu bar — macOS gets the standard app menu (About/Services/
            // Hide/Quit ⌘Q), Edit clipboard verbs routed to the focused input, and
            // a Window menu (⌘M/⌘W). Without this, `NSApp.mainMenu` stays nil: no
            // Cmd+Q, and nothing for the system menu bar to show. Set once the
            // window is open: that is when `Shell::new` ran `apply_keymap`, so
            // `set_menus` reads the final bindings for the ⌘-key equivalents (gpui
            // snapshots the keymap at set time).
            cx.update(|cx| {
                cx.set_menus(app_menus::app_menus());
                cx.activate(true);
            })
        })
        .detach();
    });
}

/// Rebuild the main window after ⌘W left the process windowless. Registered
/// for the dock-icon reopen (`on_reopen`) and for notification clicks
/// ([`notifications::set_main_window_provider`]). `None` when a window
/// exists, when an earlier open is still in flight (its window has not
/// joined `cx.windows()` yet), or the reopen state was never installed;
/// otherwise the task that opens the window, which resolves once the window
/// exists.
fn reopen_main_window(cx: &mut App) -> Option<Task<Result<AnyWindowHandle>>> {
    let open = reopen_window(cx, |cx| {
        let reopen = cx.global::<ReopenState>();
        let (state, boot) = (reopen.state.clone(), reopen.boot.clone());
        open_main_window(state, boot, cx)
    })?;
    Some(cx.spawn(async move |_| Ok(open.await?.into())))
}

/// The reopen gate: let `open` start a window only when none exists and no
/// open is in flight. `None` when a window exists, when an earlier open is
/// still in flight (its window has not joined `cx.windows()` yet), or the
/// reopen state was never installed; otherwise the task `open` returned,
/// which resolves once the window exists.
fn reopen_window<V: 'static>(
    cx: &mut App,
    open: impl FnOnce(&mut App) -> Task<Result<WindowHandle<V>>>,
) -> Option<Task<Result<WindowHandle<V>>>> {
    if !cx.windows().is_empty() {
        return None;
    }
    let reopen = cx.try_global::<ReopenState>()?;
    // A pending open has not reached `cx.windows()` yet: the empty list
    // above is stale, and a second source in the same gap would open a
    // second main window. Let the pending one finish — its window lands in
    // the list and clears the marker.
    if reopen.open_in_flight {
        return None;
    }
    Some(open(cx))
}

/// The main window's opening bounds: the last persisted size, centered on the
/// primary display (1320×880 by default). Saved by
/// [`shell::Shell::observe_window_geometry`] on every resize.
fn restored_window_bounds(cx: &mut App) -> Bounds<gpui::Pixels> {
    let window_settings = settings::current(cx);
    Bounds::centered(
        None,
        size(
            px(window_settings.window_width),
            px(window_settings.window_height),
        ),
        cx,
    )
}

/// Open the main window at its previous size (1320×880 by default, min 900×600)
/// with [`shell::Shell`] as the root view. Called at boot and again from
/// `on_reopen` if the dock icon is clicked after ⌘W closed the window.
///
/// The window opens asynchronously: the returned task resolves once the
/// window exists, and `Shell::new` — and with it `apply_keymap` — runs while
/// the window is built. Opens behind the reopen gate, so it requires the
/// [`ReopenState`] global (`run_app` installs it; calling without it
/// panics).
fn open_main_window(
    state: gpui::Entity<state::AppState>,
    boot: EngineBootConfig,
    cx: &mut App,
) -> Task<Result<WindowHandle<shell::Shell>>> {
    let bounds = restored_window_bounds(cx);
    open_behind_reopen_gate(
        cx,
        |cx| {
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(size(
                        px(settings::WINDOW_MIN_WIDTH),
                        px(settings::WINDOW_MIN_HEIGHT),
                    )),
                    // `kind` is deliberately left at its default `WindowKind::Normal`
                    // (gpui platform.rs WindowOptions::default), which on macOS maps
                    // to `NSNormalWindowLevel` (gpui_macos window.rs) — same as zed's
                    // main window. Nothing here raises the window level or touches
                    // presentation options; the "menu bar never appears" symptom came
                    // from the missing `set_menus` call (nil `NSApp.mainMenu`), not
                    // from window kind/level, and `appears_transparent` only affects
                    // the titlebar, not the menu bar.
                    // macOS: frameless-inset chrome like the original Electron app
                    // (`titleBarStyle: "hiddenInset"`, traffic lights at 14,15).
                    // No title text — the strip is custom-drawn (zed sets `title: None`
                    // the same way). On
                    // Linux/Windows `appears_transparent` hides the system titlebar
                    // for our custom-drawn chrome; harmless where unsupported.
                    titlebar: Some(TitlebarOptions {
                        title: None,
                        appears_transparent: true,
                        // The navigation rail is gone: the lights sit at the standard
                        // 14px inset again and the titlebar cluster (starting at 88)
                        // clears them.
                        traffic_light_position: Some(gpui::point(px(14.), px(14.))),
                    }),
                    // Our own titlebar strip drags the window (WindowControlArea::
                    // Drag + start_window_move) — mark the content view app-owned
                    // so AppKit neither dead-zones the strip nor delays clicks.
                    app_owns_titlebar_drag: true,
                    // Linux: request client-side decorations — holt draws its own
                    // unified titlebar and (under CSD) its own caption buttons
                    // (shell.rs `render_linux_caption_controls`). Leaving this unset
                    // requests SERVER decorations, which stacked a compositor
                    // titlebar on top of the app's chrome under sway/KDE, while
                    // compositors without SSD support (GNOME) went client-side
                    // anyway — frameless, and before the shell drew caption buttons,
                    // with no window controls at all. The compositor can still
                    // override via xdg-decoration negotiation; the shell re-resolves
                    // what to draw every frame.
                    window_decorations: cfg!(target_os = "linux")
                        .then_some(gpui::WindowDecorations::Client),
                    // Frosted shell (macOS): blur the desktop behind the window; the
                    // shell paints its frost surface translucent so the sidebar reads
                    // as glass (shell.rs root). Elsewhere blur support is compositor
                    // roulette — stay opaque.
                    // One source of truth with the re-apply loop in `appearance::apply`
                    // — if these two ever disagree, vibrancy dies on the first theme
                    // change and never comes back.
                    window_background: theme::Theme::of(cx).window_background_appearance(),
                    app_id: Some("holt".into()),
                    ..Default::default()
                },
                move |window, cx| {
                    window.on_window_should_close(cx, |window, cx| {
                        terminal::lifecycle::request_close(window, cx, false);
                        false
                    });
                    window.set_rem_size(px(typography::font_size(cx).pixels()));
                    // React to the user flipping macOS between light and dark. Detached:
                    // the subscription lives as long as the window does, and the window
                    // owns nothing that would drop it early.
                    appearance::observe_window(window, cx).detach();
                    cx.new(|cx| {
                        let mut shell = shell::Shell::new(state, boot, cx);
                        shell.observe_window_geometry(window, cx);
                        shell
                    })
                },
            )
        },
        // Belt and braces: assert the blur once the window actually exists. The
        // `WindowOptions` value is applied during creation, before the view is
        // attached; re-pushing it here means a window is never left opaque.
        appearance::reapply_window_background,
    )
}

/// Open a window behind the reopen gate. Marks the open before anything can
/// read a stale-empty window list — the window joins `cx.windows()` only
/// once the engine's task runs — and an internal detached task clears the
/// mark once the open settles, success or failure alike. `Task` is not
/// `Clone`, so that task is the only way to observe the open without
/// consuming it: it releases the gate, runs `once_open` once the window
/// exists, and forwards the result, while the task handed back only awaits
/// that handoff. The gate therefore never depends on the caller's task
/// discipline — awaiting, detaching or dropping the handed-back task alike
/// (dropping it cancels the handoff, never the open). Requires the
/// [`ReopenState`] global.
fn open_behind_reopen_gate<V: 'static>(
    cx: &mut App,
    open: impl FnOnce(&mut App) -> Task<Result<WindowHandle<V>>>,
    once_open: impl FnOnce(&mut App) + 'static,
) -> Task<Result<WindowHandle<V>>> {
    cx.global_mut::<ReopenState>().open_in_flight = true;
    let open = open(cx);
    let (handoff_tx, handoff_rx) = futures::channel::oneshot::channel();
    cx.spawn(async move |cx| {
        let opened = open.await;
        // The window now exists — or the open failed. Release the gate either
        // way, before anything else reads it: a failed open must leave the
        // next reopen possible.
        cx.update(|cx| cx.global_mut::<ReopenState>().open_in_flight = false);
        if opened.is_ok() {
            cx.update(once_open);
        }
        let _ = handoff_tx.send(opened);
    })
    .detach();
    // The wrapper above is detached and sends once the open settles, so no
    // live path reaches the fallback; it only keeps the caller from waiting
    // forever if the wrapper is ever dropped first.
    cx.spawn(async move |_| {
        handoff_rx
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("window open handoff was dropped")))
    })
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use gpui::TestAppContext;

    use super::*;

    /// Install what a gated open marks — the reopen state production
    /// `run_app` installs — with no window and nothing in flight.
    fn install_reopen_state(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let state = cx.new(|_| state::AppState::new());
            cx.set_global(ReopenState {
                state,
                boot: EngineBootConfig {
                    data_dir: PathBuf::from("unused"),
                },
                open_in_flight: false,
            });
        });
    }

    /// The engine's open of an empty window: what `open_main_window` does
    /// with the Shell, minus the tree only production can build.
    fn open_empty_window(cx: &mut App) -> Task<Result<WindowHandle<gpui::Empty>>> {
        cx.open_window(WindowOptions::default(), |_, cx| cx.new(|_| gpui::Empty))
    }

    #[gpui::test]
    fn main_window_bounds_come_from_the_persisted_size(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        cx.update(|cx| {
            let mut saved = settings::UiSettings::default();
            saved.window_width = 1101.0;
            saved.window_height = 733.0;
            settings::init(saved, dir.path(), cx);
            assert_eq!(restored_window_bounds(cx).size, size(px(1101.0), px(733.0)));
        });
    }

    /// An empty window reopened the way the Dock and notification sources
    /// reopen the main window, with no once-open step.
    fn reopen_empty_window(cx: &mut App) -> Option<Task<Result<WindowHandle<gpui::Empty>>>> {
        reopen_window(cx, |cx| {
            open_behind_reopen_gate(cx, open_empty_window, |_| {})
        })
    }

    /// ⌘W: close the one window on screen, leaving the process windowless.
    fn close_the_window(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let windows = cx.windows();
            let [window] = windows.as_slice() else {
                panic!("one window is on screen, found {}", windows.len());
            };
            window
                .downcast::<gpui::Empty>()
                .expect("it is the empty window")
                .update(cx, |_, window, _| window.remove_window())
                .unwrap();
            assert!(cx.windows().is_empty());
        });
    }

    /// `open_window` puts a window in the list only once its task runs, so
    /// an open holds the reopen gate from the call until the window exists —
    /// a second source in that gap is refused — and releases it once it
    /// does, or the next ⌘W could never be followed by a reopen. The
    /// once-open step runs with the window in the list: asserting the window
    /// background on a window that does not exist yet is what it exists to
    /// avoid.
    #[gpui::test]
    async fn an_open_holds_the_reopen_gate_until_its_window_exists(cx: &mut TestAppContext) {
        install_reopen_state(cx);
        let step_found_the_window = Rc::new(Cell::new(false));
        let found = step_found_the_window.clone();
        let open = cx
            .update(|cx| {
                reopen_window(cx, |cx| {
                    open_behind_reopen_gate(cx, open_empty_window, move |cx| {
                        found.set(cx.windows().len() == 1)
                    })
                })
            })
            .expect("no window and nothing in flight: the reopen starts");
        // Nothing has run yet: still no window, and the gate is held.
        cx.update(|cx| {
            assert!(cx.windows().is_empty());
            assert!(reopen_empty_window(cx).is_none());
        });
        assert!(!step_found_the_window.get());
        let window = open.await.expect("the open succeeds");
        assert_eq!(cx.update(|cx| cx.windows()), vec![window.into()]);
        assert!(step_found_the_window.get());
        // A window exists: the gate stays shut on the window list.
        cx.update(|cx| assert!(reopen_empty_window(cx).is_none()));
        // ⌘W, then another reopen. The settled open released the gate; a
        // marker left set would refuse every later Dock or notification
        // rebuild.
        close_the_window(cx);
        let reopened = cx
            .update(reopen_empty_window)
            .expect("the window is gone and no open is in flight: the reopen starts");
        reopened.await.expect("the second open succeeds");
        assert_eq!(cx.update(|cx| cx.windows().len()), 1);
    }

    /// The boot open and the Dock reopen detach the task they are handed; a
    /// caller that drops it instead must not take the window — and the gate —
    /// down with it. The open is the app's, not the task's: the window still
    /// appears, and a marker stranded by the dropped task would refuse every
    /// later Dock or notification rebuild.
    #[gpui::test]
    async fn a_dropped_open_task_still_opens_the_window_and_releases_the_gate(
        cx: &mut TestAppContext,
    ) {
        install_reopen_state(cx);
        cx.update(|cx| {
            drop(reopen_empty_window(cx).expect("nothing exists: the reopen starts"));
            // The gate is still held: the open did not go away with the task.
            assert!(reopen_empty_window(cx).is_none());
        });
        cx.run_until_parked();
        assert_eq!(
            cx.update(|cx| cx.windows().len()),
            1,
            "the window opened anyway"
        );
        // ⌘W, then another reopen goes through: the gate was released.
        close_the_window(cx);
        let reopened = cx
            .update(reopen_empty_window)
            .expect("the window is gone and no open is in flight: the reopen starts");
        reopened.await.expect("the second open succeeds");
        assert_eq!(cx.update(|cx| cx.windows().len()), 1);
    }

    /// An open the engine refuses: the task settles with an error, as
    /// `open_window` does when the platform cannot create the window.
    fn refuse_to_open(cx: &mut App) -> Task<Result<WindowHandle<gpui::Empty>>> {
        cx.spawn(async move |_| Err(anyhow::anyhow!("the platform refused the window")))
    }

    /// A failed open is still a settled open. It releases the gate — the next
    /// Dock or notification click must be able to try again — hands the
    /// caller the engine's own error, and never runs the once-open step,
    /// which would assert a window that does not exist.
    #[gpui::test]
    async fn a_failed_open_releases_the_gate_without_running_the_once_open_step(
        cx: &mut TestAppContext,
    ) {
        install_reopen_state(cx);
        let step_ran = Rc::new(Cell::new(false));
        let ran = step_ran.clone();
        let open = cx
            .update(|cx| {
                reopen_window(cx, |cx| {
                    open_behind_reopen_gate(cx, refuse_to_open, move |_| ran.set(true))
                })
            })
            .expect("no window and nothing in flight: the reopen starts");
        // The failing open is still an open in flight: the gate is held.
        cx.update(|cx| assert!(reopen_empty_window(cx).is_none()));
        assert_eq!(
            open.await.unwrap_err().to_string(),
            "the platform refused the window"
        );
        assert!(!step_ran.get());
        assert!(cx.update(|cx| cx.windows().is_empty()));
        let reopened = cx
            .update(reopen_empty_window)
            .expect("the failed open released the gate: the next reopen starts");
        reopened.await.expect("the second open succeeds");
        assert_eq!(cx.update(|cx| cx.windows().len()), 1);
    }

    /// The Dock click and the notification clicks reenter through
    /// `reopen_main_window`: it goes through the same gate, so an open
    /// already in flight refuses it, and the refusal leaves that open to
    /// finish.
    #[gpui::test]
    async fn the_main_window_reopen_is_refused_while_another_open_is_in_flight(
        cx: &mut TestAppContext,
    ) {
        install_reopen_state(cx);
        let open = cx
            .update(reopen_empty_window)
            .expect("nothing exists: the reopen starts");
        cx.update(|cx| {
            assert!(reopen_main_window(cx).is_none());
            assert!(cx.windows().is_empty());
        });
        open.await.expect("the open in flight finishes undisturbed");
        assert_eq!(cx.update(|cx| cx.windows().len()), 1);
    }
}
