//! The app shell (holt `__root.tsx`): global navigation rail + inset rounded
//! application window holding the sidebar, main panel and optional right
//! "Changes" pane, plus the connection gate.
//!
//! Layout is holt's: collapsible drag-resizable sidebar (208–400px, default
//! 256) with a 200ms ease-out width transition; main panel with an h-11 header,
//! content outlet, and a reserved h-6 status strip so later content never
//! shifts; right pane scaffold (360px floor, default 520), hidden by default.
//! Widths/collapsed state persist to `ui-settings.json` (debounced).
//!
//! Resize handles use gpui's drag-and-drop pattern (an `on_drag` with an empty
//! ghost view + `on_drag_move::<Marker>` on the root), the same idiom as Zed's
//! dock. Double-clicking a handle resets that pane to its default width.

use std::borrow::Cow;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use chrono::Utc;
use gpui::{
    Action, AnyElement, App, ClipboardItem, Context, Empty, Entity, FocusHandle, Focusable as _,
    IntoElement, Keystroke, ModifiersChangedEvent, MouseButton, MouseDownEvent, MouseUpEvent,
    Pixels, Point, Render, SharedString, Subscription, Task, Window, WindowControlArea, actions,
    div, img, prelude::*, px,
};

use holt_rpc::methods;

use crate::changes::{Changes, ChangesEvent};
use crate::chat_manager::{ChatManagerEvent, ChatManagerPage};
use crate::composer::{Composer, ComposerEvent, ComposerInput, ComposerInputEvent};
use crate::files::FileStateMap;
use crate::files::tree::{FileMenuTarget, FileTreeEvent, FileTreePanel};
use crate::files::viewer::{FileScope, FileViewerEvent};
use crate::git_panel::{GitPanel, GitPanelEvent};
use crate::i18n::t;
use crate::icons::{self, icon};
use crate::keybinding::dynamic_key_binding;
use crate::loaders;
use crate::motion::{self, AnimationExt as _, MotionSpec, RESIZE, TAB_SLIDE};
use crate::popover::{self, Loadable};
use crate::rail;
use crate::scheduled::{ScheduledEvent, ScheduledPage};
use crate::settings::appearance::AppearancePage;
use crate::settings::archived::ArchivedPage;
use crate::settings::providers::{ProvidersPage, ProvidersPageEvent};
use crate::settings::shortcuts::{ShortcutsEvent, ShortcutsPage};
use crate::settings::{
    self, CHAT_PANEL_MIN, FILE_TREE_DEFAULT, FILE_TREE_MIN, JUMP_SLOTS, KeymapConfig,
    RIGHT_PANE_DEFAULT, RIGHT_PANE_MIN, SIDEBAR_DEFAULT, SIDEBAR_MAX, SIDEBAR_MIN, SavePolicy,
    ShortcutId, SidebarOrganization, SidebarSort, TERMINAL_DEFAULT_HEIGHT, UiSettings, badge_combo,
    jump_hints_visible, platform_combo,
};
use crate::state::{AppState, EngineBootConfig, GatePhase, Indicator, format_time_ago};
use crate::terminal::panel::{TerminalPanel, ToggleTerminal, clamp_terminal_height};
use crate::theme::Theme;
use crate::transcript::{self, Transcript, TranscriptEvent};

mod about;
mod chat_controls;
mod chat_list;
mod chat_menu;
mod external_apps;
mod menu_bar;
mod navigation;
mod new_chat_picker;
mod notices;
mod panes;
mod right_pane;
mod settings_dialog;
#[cfg(test)]
pub(crate) use settings_dialog::{
    SETTINGS_DIALOG_HEADER_HEIGHT, settings_dialog_size, settings_nav_width,
};
mod spaces;
mod tabs;
mod titlebar;
mod todo_list;
mod update;

pub use chat_list::*;
use chat_menu::ChatMenuState;
mod file_lookup;
mod file_sidebar;
use external_apps::*;
pub use navigation::*;
use new_chat_picker::NewChatPicker;
use notices::*;
use panes::*;
pub use right_pane::*;
use spaces::{AddSpaceFlow, RenameSpaceDialog, SidebarDisclosureMotion};
pub use titlebar::*;

actions!(
    shell,
    [
        ToggleSidebar,
        ToggleChanges,
        AddSpacePalette,
        OpenFileLookup,
        NewSession,
        OpenSettings,
        /// The Windows menu bar's Exit: routed through the same close gate as
        /// the window's caption button (see `terminal::lifecycle`), never
        /// straight to `cx.quit()`.
        QuitApp,
        NextSession,
        PrevSession,
        ArchiveSession,
        OpenChatManager,
        /// ⌘⇧R — Scheduled reached without the sidebar's "..." menu.
        OpenScheduled
    ]
);

/// Inset of the desktop frame from the window edge: flush (the app fills
/// the whole window; the old navigation rail inset is gone).
const SHELL_INSET: f32 = 0.0;
/// Corner radius of the app's rounded frame.
const APP_RADIUS: f32 = 12.0;

/// Open the session at `slot` (zero-based) of the sidebar's active list. One
/// action carrying the slot, rather than nine near-identical action types.
#[derive(Clone, PartialEq, Action)]
#[action(namespace = shell, no_json)]
pub struct JumpSession(pub usize);

/// The usage popover's category row: opens the report tab and reveals that
/// section — expanded and scrolled into view. The payload is the report
/// section id (`system`, `tools`, `rules`, `skills`, `mcp-0`, `conversation`).
#[derive(Clone, PartialEq, Action)]
#[action(namespace = shell, no_json)]
pub struct OpenContextUsageSection(pub SharedString);

/// (Re-)apply the whole app keymap: clears every binding, restores the composer
/// map, then binds the customizable shortcuts from `keymap`. Invalid persisted
/// combos fall back to that shortcut's default.
pub fn apply_keymap(cx: &mut App, keymap: &KeymapConfig) {
    let os = cx.platform_info().os;
    let valid_or_default = |combo: &str, fallback: &str| {
        let candidate = platform_combo(combo);
        if Keystroke::parse_with_os(&candidate, os).is_ok() {
            candidate
        } else {
            tracing::warn!(%combo, "unparseable shortcut combo; using default");
            platform_combo(fallback)
        }
    };
    cx.clear_key_bindings();
    crate::composer::init(cx);
    // Fixed app-level shortcuts (Settings on every platform; ⌘Q quit, ⌘W
    // close, ⌘M minimize, ⌘H hide on macOS) — these back the native menu
    // key equivalents and must survive keymap re-application.
    crate::app_menus::bind_keys(cx);
    crate::terminal::panel::init(cx);
    cx.bind_keys([
        dynamic_key_binding(
            &valid_or_default(
                &keymap.toggle_sidebar,
                crate::settings::ShortcutId::ToggleSidebar.default_combo(),
            ),
            ToggleSidebar,
            None,
            cx,
        ),
        dynamic_key_binding(
            &valid_or_default(
                &keymap.toggle_changes,
                crate::settings::ShortcutId::ToggleChanges.default_combo(),
            ),
            ToggleChanges,
            None,
            cx,
        ),
        dynamic_key_binding(
            &valid_or_default(&keymap.toggle_terminal, "mod-j"),
            ToggleTerminal,
            None,
            cx,
        ),
        dynamic_key_binding(
            &valid_or_default(&keymap.new_session, "mod-n"),
            NewSession,
            None,
            cx,
        ),
        dynamic_key_binding(
            &valid_or_default(
                &keymap.next_session,
                crate::settings::ShortcutId::NextSession.default_combo(),
            ),
            NextSession,
            None,
            cx,
        ),
        dynamic_key_binding(
            &valid_or_default(
                &keymap.prev_session,
                crate::settings::ShortcutId::PrevSession.default_combo(),
            ),
            PrevSession,
            None,
            cx,
        ),
        dynamic_key_binding(
            &valid_or_default(&keymap.archive_session, "mod-shift-a"),
            ArchiveSession,
            None,
            cx,
        ),
        // Fixed: ⌘K summons the add-space palette (the ⌘K chip in its search
        // bar); pressing it again dismisses.
        dynamic_key_binding(&platform_combo("mod-k"), AddSpacePalette, None, cx),
        // Fixed: ⌘P opens the find-file palette (ticket 09) — the tree
        // column's search row carries the same shortcut.
        dynamic_key_binding(&platform_combo("mod-p"), OpenFileLookup, None, cx),
        // Fixed: ⌘⇧M opens the Chat manager (batch archive/delete); the
        // titlebar nav menu's Chat manager row carries the same action.
        dynamic_key_binding(&platform_combo("mod-shift-m"), OpenChatManager, None, cx),
        // Fixed: ⌘⇧R opens Scheduled — the menu row's twin, so the page
        // stays reachable in the collapsed/narrow layouts that hide the
        // menu trigger.
        dynamic_key_binding(&platform_combo("mod-shift-r"), OpenScheduled, None, cx),
    ]);
    // ⌘1..⌘9 open the sidebar's first nine rows. A slot left unbound (an empty
    // combo in a hand-edited file) binds nothing rather than falling back —
    // the user cleared it on purpose.
    let jump_bindings = (0..JUMP_SLOTS).filter_map(|slot| {
        let id = ShortcutId::JumpSession(slot);
        let combo = keymap.get(id);
        if combo.is_empty() {
            return None;
        }
        Some(dynamic_key_binding(
            &valid_or_default(combo, id.default_combo()),
            JumpSession(slot),
            None,
            cx,
        ))
    });
    cx.bind_keys(jump_bindings.collect::<Vec<_>>());
}

/// The settings sections.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsSection {
    General,
    Providers,
    Appearance,
    Shortcuts,
    Skills,
    Mcp,
    Archived,
}

impl SettingsSection {
    pub const ALL: [SettingsSection; 7] = [
        SettingsSection::General,
        SettingsSection::Providers,
        SettingsSection::Appearance,
        SettingsSection::Shortcuts,
        SettingsSection::Skills,
        SettingsSection::Mcp,
        SettingsSection::Archived,
    ];

    /// The stable identity slug for element ids and test selectors —
    /// never the label: the label is localized, and an id built from it
    /// would change with the language and reset hover/focus state on a
    /// switch (see the same rule in `theme_selector` and `menu_bar`).
    pub fn slug(self) -> &'static str {
        match self {
            SettingsSection::General => "general",
            SettingsSection::Providers => "providers",
            SettingsSection::Appearance => "appearance",
            SettingsSection::Shortcuts => "shortcuts",
            SettingsSection::Skills => "skills",
            SettingsSection::Mcp => "mcp",
            SettingsSection::Archived => "archived",
        }
    }

    /// Sidebar + header label (holt settings-sidebar.tsx SECTIONS / __root.tsx
    /// `settingsTitle` — the same strings in both places). Localized through
    /// the catalog; render sites (the settings sidebar) receive a `Cow`.
    pub fn label(self) -> Cow<'static, str> {
        match self {
            SettingsSection::Providers => t!("shell_chrome.settings_section.providers"),
            SettingsSection::Appearance => t!("shell_chrome.settings_section.appearance"),
            SettingsSection::Shortcuts => t!("shell_chrome.settings_section.shortcuts"),
            SettingsSection::Skills => t!("shell_chrome.settings_section.skills"),
            SettingsSection::Mcp => t!("shell_chrome.settings_section.mcp"),
            SettingsSection::General => t!("shell_chrome.settings_section.general"),
            SettingsSection::Archived => t!("shell_chrome.settings_section.archived"),
        }
    }
}

/// What the main outlet shows. Settings is a dialog over this route, not a
/// route of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Chat,
    /// The usage page (aggregate token usage over time).
    Usage,
    /// The Chat manager page (glossary) — global batch session operations.
    ChatManager,
    /// The Scheduled page (glossary: Routine).
    Scheduled,
}

/// The chat-row Rename dialog.
struct RenameChatDialog {
    chat_id: String,
    input: Entity<ComposerInput>,
    /// Focus the input on the dialog's first paint (opened without window access).
    focus_pending: bool,
    _events: Subscription,
}

/// One right-pane subagent tab: the doc it shows, its strip title, and the
/// read-only transcript entity whose drop tears the view down.
struct SubagentTab {
    doc_id: String,
    title: SharedString,
    transcript: Entity<Transcript>,
    /// Keeps a frozen-blob fetch alive (it falls back to a live doc watch).
    _fetch: Option<Task<()>>,
    /// Spawn chips INSIDE the subagent transcript open their own tabs.
    _events: Subscription,
}

/// One right-pane process log. `panel_key` is the session that opened it;
/// cleanup uses that key, not whichever chat is selected now.
struct ProcessLogTab {
    process_id: String,
    panel_key: String,
    title: SharedString,
    command: String,
    started_at: u64,
    _observe: Subscription,
    view: Entity<crate::terminal::log::ProcessLogPane>,
}

pub struct Shell {
    state: Entity<AppState>,
    transcript: Entity<Transcript>,
    composer: Entity<Composer>,
    /// Measured height of the bottom chrome stack (status strip + composer)
    /// the full-height transcript scrolls under — written by a
    /// paint-time canvas each frame, read the NEXT frame for the transcript's
    /// bottom clearance and the jump pill's anchor.
    bottom_stack: std::rc::Rc<std::cell::Cell<f32>>,
    /// Chat Controls' internal scroll position and the TodoCard whose long
    /// list is explicitly expanded. Neither is business state; only the
    /// panel open preference is persisted in UiSettings.
    chat_controls_bg_scroll: gpui::ScrollHandle,
    chat_controls_todo_scroll: gpui::ScrollHandle,
    chat_controls_todo_expanded: Option<String>,
    /// The width the conversation content gives up to the Chat Controls panel
    /// this frame, the tween that animates a visibility flip, and the
    /// visibility that flip was last armed for (unset until a Chat view's
    /// first frame, and again while no Chat view is on screen).
    chat_controls_inset: f32,
    chat_controls_inset_tween: Option<WidthTween>,
    chat_controls_inset_visible: Option<bool>,
    /// The `WatchCheckoutDiffs` frames behind Chat Controls' read-only
    /// Changes summary, folded by the same [`crate::changes::apply_diff_frame`]
    /// the Changes pane uses. Lives only while the panel is visible with a
    /// git-detected chat selected; the fields below reset with it, so a
    /// hidden panel leaves no stale summary and no live subscription.
    chat_controls_changes: Vec<holt_proto::CheckoutDiff>,
    /// The summary's live subscription. Dropped (cancelling the stream) the
    /// moment the panel hides, the route leaves Chat, the selection clears,
    /// or the chat's space is not git-detected.
    chat_controls_watch: Option<Task<()>>,
    /// Set when the stream's opening list frame (the snapshot) has been
    /// processed: before it the summary is Loading, after it a missing
    /// frame for this chat's checkout means Unwatched — never clean.
    chat_controls_snapshot_seen: bool,
    /// The subscription failed to start or ended mid-stream (retrying with
    /// the sync.rs cadence while the panel stays visible). `Some` carries
    /// the error detail; the banner composes the translation. A named
    /// state — never a downgrade to clean.
    chat_controls_watch_failed: Option<String>,
    /// Collapsed group sections, keyed by organization + id and persisted by key.
    pub(super) sidebar_collapsed_groups: std::collections::HashSet<String>,
    /// Project ids whose complete session list is explicitly shown. Large
    /// projects otherwise rest at a five-row preview.
    pub(super) sidebar_expanded_projects: std::collections::HashSet<String>,
    /// In-flight disclosure tweens, shared by the project groups.
    pub(super) sidebar_disclosure_motion:
        std::collections::HashMap<String, SidebarDisclosureMotion>,
    /// The jump-hint overlay: true while the held modifiers exactly match a
    /// jump shortcut, which swaps the first nine rows' time-ago for their
    /// key-cap chip (t3code's `showJumpHints`). Frame-transient — window
    /// deactivation clears it, so a chip cannot stick after an app switch
    /// swallows the key-up.
    pub(super) jump_hints: bool,
    /// The window title this process last pushed to the platform — the
    /// render pass only crosses the FFI on a change.
    window_title: Option<String>,
    /// Lazy panes: no entity (and no RPC) until first opened.
    terminal: Option<Entity<TerminalPanel>>,
    /// Armed workflow-stop confirmation from Chat Controls' Background
    /// section (issue #77), between the first stop click and its lapse —
    /// see [`chat_controls::WorkflowStopArm`] for what it is keyed on. A
    /// chat switch clears it during render (no notify, the frame being built
    /// already reflects it); the 2.5 s timer retires its own arm; a settled
    /// run leaves the list, leaving the arm nothing to act on. Mirrors the
    /// transcript row's own arm — stopping a run is irreversible.
    workflow_stop_arm: Option<chat_controls::WorkflowStopArm>,
    /// Armed Resume confirmation from Chat Controls' Goal section, between
    /// the first click and its lapse — see [`chat_controls::GoalResumeArm`]
    /// for what it is keyed on. A chat switch clears it during render, the
    /// 2.5 s timer retires its own arm, and a goal that is no longer paused
    /// leaves it nothing to confirm.
    goal_resume_arm: Option<chat_controls::GoalResumeArm>,
    /// Embedded terminal host for right-pane Terminal surfaces — a SEPARATE
    /// entity from the bottom drawer's (own PTYs, own grid geometry; one
    /// panel can only size one visible grid at a time).
    right_terminal: Option<Entity<TerminalPanel>>,
    /// Latest-request Context report, shared by each chat's reusable surface.
    context_usage: Option<Entity<crate::chat_usage::ContextUsagePanel>>,
    /// The surface-tab strip's `+` menu (File / Terminal / Git rows).
    right_plus: popover::Popup<()>,
    /// External workspace application picker in the session titlebar.
    external_app_menu: popover::Popup<ExternalApp>,
    nav_menu: popover::Popup<chat_list::NavMenu>,
    /// Applications detected on the host and offered by the picker.
    external_apps: Vec<ExternalApp>,
    /// Diff surfaces by id — each tab its own [`Changes`] viewer with its own
    /// scope/base pick and diff watch (multiple diff panels, user request).
    diffs: std::collections::HashMap<u64, Entity<Changes>>,
    /// Chat Controls' canonical working-tree Diff tab per panel key. A
    /// summary click re-aims and re-activates the registered tab instead of
    /// stacking another; the `+` menu's fresh tabs and the History/Commit
    /// pinned tabs never enter the registry, so they are never re-aimed.
    /// Entries die with their tab (close_right_surface), and no checkout
    /// identity is stored here — the entity re-resolves against the
    /// selected chat itself.
    worktree_diff_tabs: std::collections::HashMap<String, u64>,
    /// Event hookups for [`Self::diffs`] (History rows opening commit tabs).
    diff_subs: std::collections::HashMap<u64, Subscription>,
    diff_seq: u64,
    /// Git panel surfaces by id — each tab its own [`GitPanel`] history
    /// view (ticket 03).
    git_panels: std::collections::HashMap<u64, Entity<GitPanel>>,
    /// Event hookups for [`Self::git_panels`] (graph commit-row clicks,
    /// ticket 06).
    git_subs: std::collections::HashMap<u64, Subscription>,
    git_seq: u64,
    /// Subagent transcript surfaces by id — each tab a read-only
    /// [`Transcript`] pinned to its subagent doc.
    subagent_tabs: std::collections::HashMap<u64, SubagentTab>,
    subagent_seq: u64,
    /// Background-process log tabs by id. The handle is [`RightSurface::ProcessLog`].
    process_logs: std::collections::HashMap<u64, ProcessLogTab>,
    process_log_seq: u64,
    /// The Turn review surfaces by id (ADR-turn-change-sets-and-review ticket 04) — read-only
    /// per-file diffs over one Turn's change set.
    turn_reviews: std::collections::HashMap<u64, Entity<crate::turn_review::TurnReview>>,
    turn_review_seq: u64,
    /// The live Turn review companion: the one surface Review affordances
    /// open or re-aim, so a new selection replaces the active view.
    turn_review_id: Option<u64>,
    /// Ordered surface tabs per panel key (drag-reorderable; stale entries —
    /// closed terminals/diffs — are skipped at read time).
    right_tabs: std::collections::HashMap<String, Vec<RightSurface>>,
    /// In-flight surface-tab drag (slide animation state).
    right_tab_drag: Option<RightTabDragState>,
    /// Surface-tab strip scroll (the strip overflows horizontally, t3
    /// ScrollArea-style; drag drop-math reads the offset back out).
    right_tab_scroll: gpui::ScrollHandle,
    /// The far-right File tree panel (lazy: no entity until first shown).
    file_tree: Option<Entity<crate::files::tree::FileTreePanel>>,
    /// Whether the File tree column shows. Session state (the width is the
    /// persisted part); default visible — Chat | contents | tree is the
    /// feature's reference arrangement.
    file_tree_visible: bool,
    /// The File tree column's width tween.
    file_tree_tween: Option<WidthTween>,
    /// Space-owned file tabs (ADR-file-editing-state-belongs-to-spaces): open tabs, their viewers, and the
    /// strip's selected tab, keyed by space.
    file_state: FileStateMap,
    /// Event hookups for open file viewers (resolved-path bookkeeping).
    file_viewers_sub: std::collections::HashMap<u64, Subscription>,
    /// A modified file tab awaiting its close decision (Save/Discard/
    /// Cancel), bound to the space it lived in when the dialog opened — a
    /// switch mid-dialog cannot strand or misapply it.
    dirty_file_close: Option<(String, u64)>,
    /// A space whose removal is gated on its modified file tabs.
    dirty_space_close: Option<String>,
    /// Tabs whose close is held until their in-flight save settles (a failed
    /// save keeps the tab — the draft must survive).
    closing_after_save: std::collections::HashSet<u64>,
    /// Whether the quit lifecycle already holds this shell's entity.
    lifecycle_attached: bool,
    /// The tree panel's open-request subscription.
    _file_tree_events: Option<Subscription>,
    /// The tree panel's expansion-persistence observation.
    _file_tree_expansion: Option<Subscription>,
    /// The File tree's context menu (ticket 06): the menu target plus the
    /// owning Space it opened under.
    file_menu: popover::Popup<(FileMenuTarget, String)>,
    /// The find-file palette (ticket 09, ⌘P), `Some` while open.
    file_lookup: Option<file_lookup::FileLookup>,
    /// The create/rename dialog opened from that menu.
    file_op_dialog: Option<file_sidebar::FileOpDialog>,
    /// Bumped whenever a new file-op dialog opens — stale in-flight errors
    /// from a previous dialog never land in the current one.
    file_op_epoch: u64,
    /// The File tree's pending cut (ticket 07): the entry, its display
    /// name, and the Space it was cut in. A paste never acts on a
    /// different Space after navigation.
    file_cut: Option<file_sidebar::FileCut>,
    /// A trash request held for its Save-all/Discard-all/Cancel decision
    /// (ticket 07), bound to the Space it came from.
    file_trash_confirm: Option<file_sidebar::FileTrashConfirm>,
    /// Id mint for file tabs.
    file_seq: u64,
    /// Chat outlet vs the remaining full-page routes.
    route: Route,
    /// Open settings section, `Some` while the settings dialog is up.
    settings_section: Option<SettingsSection>,
    /// Keyboard target for the settings dialog (Escape closes it).
    settings_dialog_focus: FocusHandle,
    /// Focus the dialog on its first paint after opening.
    settings_focus_pending: bool,
    /// Route history behind the titlebar back/forward buttons.
    nav: NavHistory,
    archived_page: Option<Entity<ArchivedPage>>,
    appearance_page: Option<Entity<AppearancePage>>,
    shortcuts_page: Option<Entity<ShortcutsPage>>,
    providers_page: Option<Entity<ProvidersPage>>,
    providers_sub: Option<Subscription>,
    skills_page: Option<Entity<crate::settings::skills::SkillsPage>>,
    mcp_page: Option<Entity<crate::settings::mcp::McpPage>>,
    general_page: Option<Entity<crate::settings::general::GeneralPage>>,
    /// Update-check outcomes from the General page (dialog / notices).
    general_sub: Option<Subscription>,
    mcp_sub: Option<Subscription>,
    usage_page: Option<Entity<crate::settings::usage::UsagePage>>,
    chat_manager_page: Option<Entity<ChatManagerPage>>,
    chat_manager_sub: Option<Subscription>,
    scheduled_page: Option<Entity<ScheduledPage>>,
    scheduled_sub: Option<Subscription>,
    shortcuts_sub: Option<Subscription>,
    /// Session-row context menu, including the Copy submenu.
    chat_menu: popover::Popup<ChatMenuState>,
    /// The Windows titlebar strip's File/Edit/View/Help menu (never opens
    /// off Windows — the strip itself is Windows-only).
    menu_bar: popover::Popup<menu_bar::MenuBarState>,
    chat_copy_task: Option<Task<()>>,
    rename_dialog: Option<RenameChatDialog>,
    /// Chat id awaiting delete confirmation.
    delete_confirm: Option<String>,
    /// The Turn card's pending restore: `(chat_id, message_id)`.
    restore_confirm: Option<(String, String)>,
    /// A planned rewind awaiting confirmation
    /// (ADR-rewind-to-a-message-is-all-or-nothing).
    rewind_confirm: Option<crate::rewind::RewindConfirm>,
    /// Latest plan/confirm interaction. Chat switches invalidate every reply
    /// from the previous chat; only an applied confirm outlives its epoch so
    /// it can still refill the chat it rewound.
    rewind_epoch: u64,
    /// The app-update dialog is open (download confirm / progress / restart).
    update_dialog: bool,
    /// The About Holt dialog (app menu) is open.
    about_dialog: bool,
    /// Chat id awaiting archive confirmation.
    archive_confirm: Option<String>,
    /// Space-row context menu (dropdown rows): (space id, window position).
    space_menu: popover::Popup<(String, Point<Pixels>)>,
    rename_space_dialog: Option<RenameSpaceDialog>,
    /// Space id awaiting delete confirmation (hard delete + session cascade).
    delete_space_confirm: Option<String>,
    /// The add-space palette (⌘K-style folder search), `Some`
    /// while open.
    add_space: Option<AddSpaceFlow>,
    /// The New Chat project picker (the sidebar's New chat row / ⌘N),
    /// `Some` while open.
    new_chat_picker: Option<NewChatPicker>,
    /// The sidebar's space-filter dropdown.
    spaces_menu: popover::Popup<spaces::SpacesMenu>,
    /// The sidebar's view-options dropdown (project/timeline/attention grouping
    /// and session sort order).
    sidebar_view_menu: popover::Popup<spaces::SidebarViewMenu>,
    /// Natural-tab-order focus target for the icon-only view-options button.
    sidebar_view_trigger_focus: gpui::FocusHandle,
    /// Scroll position and viewport geometry of the sidebar lists region.
    sidebar_scroll: gpui::ScrollHandle,
    /// `settings.last_space_id` applied once after the first spaces frame.
    space_boot_applied: bool,
    /// Stacked top-right notification chips — replaces the inline sidebar
    /// notice strip. Each entry owns its own 2s auto-dismiss timer that's
    /// paused on hover. Click the × to dismiss early.
    holt_notices: Vec<HoltNotice>,
    next_holt_notice_id: u64,
    mutate_task: Option<Task<()>>,
    /// Kept for the failed-gate "Retry" action.
    boot: EngineBootConfig,
    settings: UiSettings,
    /// Session-scoped panel open flags (terminal / changes per chat); heights
    /// stay in [`UiSettings`].
    panels: SessionPanels,
    /// The panel key of the chat currently shown ("" = new-chat canvas).
    active_chat: String,
    /// Last rendered sidebar order (key + estimated height) — the FLIP baseline
    /// for the §1.6 resort glide.
    sidebar_prev_order: Vec<(String, f32)>,
    /// Per-key paint offsets of the resort in flight, keyed elements restart on
    /// `resort_epoch` bumps.
    sidebar_resort: std::collections::HashMap<String, f32>,
    /// Keys that just appeared in a live list (fade in, no glide).
    sidebar_new_keys: std::collections::HashSet<String>,
    resort_epoch: usize,
    /// In-flight session-row drag (sidebar manual reorder).
    sidebar_drag: Option<SidebarRowDragState>,
    /// Each rendered session row's (chat id, content y, pinned, group key) —
    /// the drag slot math reads it instead of assuming a flat list (rows now
    /// live inside space groups whose chrome offsets the rows).
    sidebar_drag_geometry: Option<chat_list::SidebarDragGeometry>,
    /// Session row under the pointer, so that row can show its quick actions.
    session_row_hover: SessionRowHover,
    /// Last observed `window.is_window_active()` — rising edge fires a
    /// ProbeSync so a broadcast-deaf room heals as the user looks at the app.
    was_window_active: bool,
    /// Dev/testing knobs (`HOLT_OPEN_DIALOG`, `HOLT_FORCE_GATE`,
    /// `HOLT_DEMO_UPLOAD`) — see [`Shell::new`].
    debug_dialog: Option<String>,
    debug_gate: Option<GatePhase>,
    debug_upload: Option<String>,
    sidebar_tween: Option<WidthTween>,
    right_tween: Option<WidthTween>,
    /// Mirrors `right_tween` only for takeover entry/exit, allowing the visible
    /// right-panel contents to resize with their outer frame in that mode.
    right_takeover_content_tween: Option<WidthTween>,
    /// Conversation-width tween used only while entering/leaving right-pane
    /// takeover. Normal right-pane open/close keeps the upstream flex behavior.
    main_takeover_tween: Option<WidthTween>,
    /// Changes-panel takeover (the header's expand button): the panel fills
    /// everything right of the sidebar and the conversation column collapses
    /// to zero. Session-local view state — never persisted, reset on close.
    right_pane_expanded: bool,
    /// Viewport width stamped each frame at render — the expanded panel's
    /// width target and the physical ceiling for free-form resizing
    /// ([`Self::right_target`] has no `Window`).
    viewport_width: f32,
    terminal_tween: Option<WidthTween>,
    /// Last observed `window.is_fullscreen()` (`None` before first paint) —
    /// flips key the traffic-light inset tween.
    fullscreen: Option<bool>,
    /// 200ms ease-out tween of the cluster start on fullscreen toggles.
    titlebar_tween: Option<WidthTween>,
    /// Armed by mouse-down on a titlebar strip; the next mouse-move hands the
    /// drag to the compositor (zed's platform-titlebar pattern).
    titlebar_should_move: bool,
    /// The caption buttons holt itself draws on Linux under client-side
    /// decorations, per side, already filtered to what the compositor
    /// supports — `None` off Linux or under server decorations (where the WM
    /// draws real buttons). Re-resolved every frame at the top of `render`.
    linux_captions: Option<gpui::WindowButtonLayout>,
    /// Re-renders when the desktop's button layout changes (GNOME
    /// `button-layout` gsetting). Registered on first paint — [`Shell::new`]
    /// has no window.
    button_layout_sub: Option<Subscription>,
    /// Clears the height tween once it completes (so a closed panel unmounts).
    terminal_tween_task: Option<Task<()>>,
    /// Height-drag anchor: (pointer y, height) at mouse-down on the handle.
    terminal_drag_anchor: Option<(f32, f32)>,
    /// `motion::reduced_motion` snapshot, refreshed at the top of each render
    /// pass so [`Shell::eval_tween`] (called from `&self` render helpers) can
    /// snap without a `cx`.
    reduced_motion: bool,
    /// Set by [`Shell::eval_tween`] when any tween is mid-flight this frame;
    /// render schedules the next animation frame off it.
    motion_active: std::cell::Cell<bool>,
    /// Focus fallback (registered on first paint — [`Shell::new`] has no
    /// window): keyboard shortcuts dispatch through the window focus chain, so
    /// with nothing focused they go dead. Initial focus lands on the composer
    /// and focus lost with no successor routes back there.
    focus_sub: Option<Subscription>,
    /// Clears the jump hints when the window deactivates: a Cmd+Tab away
    /// swallows the key-up, so without this the chips stay on screen for good.
    activation_sub: Option<Subscription>,
    /// Persists the window's restore size for the next launch.
    _window_geometry: Option<Subscription>,
    /// 1s heartbeat re-rendering the working indicator (elapsed + flavour word).
    _ticker: Task<()>,
    _state_observation: Subscription,
    _composer_events: Subscription,
    /// The primary transcript's spawn-chip events (subagent tabs).
    _transcript_events: Subscription,
}

/// The `UiSettings` fields the Shell owns and publishes through
/// [`Shell::schedule_save`]. Everything else in the record (notification
/// toggles, disabled skills, diff layout, …) belongs to
/// other writers and must survive a Shell save untouched.
struct ShellSettingsFields {
    sidebar_width: f32,
    sidebar_collapsed: bool,
    terminal_height: f32,
    right_pane_width: f32,
    file_tree_width: f32,
    last_space_id: Option<String>,
    space_filter: Option<String>,
    sidebar_organization: SidebarOrganization,
    sidebar_sort: SidebarSort,
    sidebar_order: Vec<String>,
    sidebar_collapsed_groups: Vec<String>,
    sidebar_expanded_projects: Vec<String>,
    sidebar_show_pull_request: bool,
    keymap: settings::KeymapConfig,
    external_app: String,
    appearance: crate::appearance::AppearanceMode,
    theme_selection: holt_theme::ThemeSelection,
    accent: holt_theme::AccentSelection,
    surface: holt_theme::SurfacePreference,
    ui_font_family: crate::typography::UiFontFamily,
    ui_font_size: crate::typography::UiFontSize,
    file_navigation: std::collections::HashMap<String, settings::SpaceFileNavigation>,
}

impl ShellSettingsFields {
    fn capture(settings: &UiSettings) -> Self {
        Self {
            sidebar_width: settings.sidebar_width,
            sidebar_collapsed: settings.sidebar_collapsed,
            terminal_height: settings.terminal_height,
            right_pane_width: settings.right_pane_width,
            file_tree_width: settings.file_tree_width,
            last_space_id: settings.last_space_id.clone(),
            space_filter: settings.space_filter.clone(),
            sidebar_organization: settings.sidebar_organization,
            sidebar_sort: settings.sidebar_sort,
            sidebar_order: settings.sidebar_order.clone(),
            sidebar_collapsed_groups: settings.sidebar_collapsed_groups.clone(),
            sidebar_expanded_projects: settings.sidebar_expanded_projects.clone(),
            sidebar_show_pull_request: settings.sidebar_show_pull_request,
            keymap: settings.keymap.clone(),
            external_app: settings.external_app.clone(),
            appearance: settings.appearance,
            theme_selection: settings.theme_selection.clone(),
            accent: settings.accent,
            surface: settings.surface,
            ui_font_family: settings.ui_font_family.clone(),
            ui_font_size: settings.ui_font_size,
            file_navigation: settings.file_navigation.clone(),
        }
    }

    fn apply(self, current: &mut UiSettings) {
        current.sidebar_width = self.sidebar_width;
        current.sidebar_collapsed = self.sidebar_collapsed;
        current.terminal_height = self.terminal_height;
        current.right_pane_width = self.right_pane_width;
        current.file_tree_width = self.file_tree_width;
        current.last_space_id = self.last_space_id;
        current.space_filter = self.space_filter;
        current.sidebar_organization = self.sidebar_organization;
        current.sidebar_sort = self.sidebar_sort;
        current.sidebar_order = self.sidebar_order;
        current.sidebar_collapsed_groups = self.sidebar_collapsed_groups;
        current.sidebar_expanded_projects = self.sidebar_expanded_projects;
        current.sidebar_show_pull_request = self.sidebar_show_pull_request;
        current.keymap = self.keymap;
        current.external_app = self.external_app;
        current.appearance = self.appearance;
        current.theme_selection = self.theme_selection;
        current.accent = self.accent;
        current.surface = self.surface;
        current.ui_font_family = self.ui_font_family;
        current.ui_font_size = self.ui_font_size;
        current.file_navigation = self.file_navigation;
    }
}

impl Shell {
    pub fn new(state: Entity<AppState>, boot: EngineBootConfig, cx: &mut Context<Self>) -> Self {
        let observation = cx.observe(&state, |this: &mut Shell, state, cx| {
            this.on_state_changed(&state, cx);
            cx.notify();
        });
        let transcript = cx.new(|cx| Transcript::new(state.clone(), cx));
        let composer = cx.new(|cx| Composer::new(state.clone(), cx));
        // Every send glides the prompt to the viewport top and reserves the
        // reply's space below it (notes-app parity).
        let composer_events = cx.subscribe(&composer, {
            let transcript = transcript.clone();
            move |_this: &mut Shell, _, event: &ComposerEvent, cx| match event {
                ComposerEvent::Sent {
                    chat_id,
                    message_id,
                } => {
                    transcript.update(cx, |t, cx| {
                        t.on_own_send(chat_id.clone(), message_id.clone(), cx)
                    });
                }
                // The blocked-send notice's deep link (issue #71): the
                // provider setup page, not the default section.
                ComposerEvent::OpenProviderSetup => {
                    _this.open_settings(SettingsSection::Providers, cx);
                }
            }
        });
        // Spawn chips open their subagent's transcript as a right-pane tab.
        let transcript_events = cx.subscribe(&transcript, Self::on_transcript_event);
        // Working-indicator heartbeat: notify once a second while a session is
        // live so elapsed time and the flavour word stay fresh.
        let ticker = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let alive = this.update(cx, |shell: &mut Shell, cx| {
                    let live = {
                        let s = shell.state.read(cx);
                        s.selected_chat
                            .as_deref()
                            .is_some_and(|id| s.indicator_for(id, Utc::now()) != Indicator::None)
                            // The connection pill's retry countdown needs the
                            // same per-second refresh while degraded.
                            || matches!(
                                s.connectivity.state,
                                holt_proto::ConnectivityState::Offline
                                    | holt_proto::ConnectivityState::Reconnecting
                            )
                            // So does the transcript retry chip: its label is
                            // the notice's deadline against the clock.
                            || s.any_retry_pending()
                    };
                    if live {
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        });
        let settings = settings::current(cx);
        state.update(cx, |state, cx| {
            state.set_change_requests_visible(settings.sidebar_show_pull_request, cx)
        });
        // Bind the customizable shortcuts from the persisted keymap.
        apply_keymap(cx, &settings.keymap);
        // Dev/testing knob: `HOLT_OPEN_ROUTE=settings[/<section>]` boots
        // with the settings dialog open on that section — these pages have
        // no deep link and synthetic input can't reach them on headless
        // compositors. The conversation route stays Chat underneath.
        let env_route = std::env::var("HOLT_OPEN_ROUTE").ok();
        let boot_settings = match env_route.as_deref() {
            Some("settings") | Some("settings/general") => Some(SettingsSection::General),
            Some("settings/providers") => Some(SettingsSection::Providers),
            Some("settings/appearance") => Some(SettingsSection::Appearance),
            Some("settings/shortcuts") => Some(SettingsSection::Shortcuts),
            Some("settings/skills") => Some(SettingsSection::Skills),
            Some("settings/archived") => Some(SettingsSection::Archived),
            _ => None,
        };
        let route = match env_route.as_deref() {
            // `usage` boots straight into the usage page.
            Some("usage") | Some("settings/usage") => Route::Usage,
            // `chats` boots straight into the Chat manager page.
            Some("chats") => Route::ChatManager,
            Some("scheduled") => Route::Scheduled,
            // `new` pins the new-chat canvas (suppresses boot auto-select).
            Some("new") => {
                state.update(cx, |s, _| s.auto_selected = true);
                Route::Chat
            }
            _ => Route::Chat,
        };
        // More capture knobs of the same kind: `HOLT_OPEN_DIALOG=rename|delete`
        // opens that dialog for the first chat once chats land; `=model` pops
        // the combined provider/model menu once the shell is Ready;
        // `HOLT_FORCE_GATE=failed` renders that gate regardless of real
        // connection state (display-only — for styling passes).
        let debug_dialog = std::env::var("HOLT_OPEN_DIALOG").ok();
        // `HOLT_DEMO_UPLOAD=<pct>:<image path>` fabricates an in-flight image
        // send on the selected chat (echo bubble + frozen thumbnail progress
        // ring) — display-only; a real upload can't be paused for a capture.
        let debug_upload = std::env::var("HOLT_DEMO_UPLOAD").ok();
        let debug_gate = match std::env::var("HOLT_FORCE_GATE").ok().as_deref() {
            Some("failed") => Some(GatePhase::Failed("Could not reach the holt engine".into())),
            _ => None,
        };
        let nav = NavHistory::new(match route {
            Route::Chat => NavEntry::Chat(String::new()),
            Route::Usage => NavEntry::Usage,
            Route::ChatManager => NavEntry::ChatManager,
            Route::Scheduled => NavEntry::Scheduled,
        });
        // A window rebuilt after ⌘W starts with the session still selected.
        // Seeding the active chat keeps that from reading as a chat switch —
        // a switch would reveal the chat and re-expand its persisted-collapsed
        // project. Only selection changes this Shell actually observes reveal.
        let initial_chat = state.read(cx).selected_chat.clone().unwrap_or_default();
        Self {
            state,
            transcript,
            composer,
            // Seed with the compact composer stack's rough height so the
            // first frame's clearance isn't zero (the measure corrects it).
            bottom_stack: std::rc::Rc::new(std::cell::Cell::new(120.0)),
            chat_controls_bg_scroll: gpui::ScrollHandle::new(),
            chat_controls_todo_scroll: gpui::ScrollHandle::new(),
            chat_controls_todo_expanded: None,
            chat_controls_inset: 0.0,
            chat_controls_inset_tween: None,
            chat_controls_inset_visible: None,
            chat_controls_changes: Vec::new(),
            chat_controls_watch: None,
            chat_controls_snapshot_seen: false,
            chat_controls_watch_failed: None,
            sidebar_collapsed_groups: settings.sidebar_collapsed_groups.iter().cloned().collect(),
            sidebar_expanded_projects: settings.sidebar_expanded_projects.iter().cloned().collect(),
            sidebar_disclosure_motion: std::collections::HashMap::new(),
            jump_hints: false,
            window_title: None,
            terminal: None,
            workflow_stop_arm: None,
            goal_resume_arm: None,
            right_terminal: None,
            context_usage: None,
            right_plus: popover::Popup::default(),
            external_app_menu: popover::Popup::default(),
            nav_menu: popover::Popup::default(),
            external_apps: available_external_apps(),
            diffs: std::collections::HashMap::new(),
            worktree_diff_tabs: std::collections::HashMap::new(),
            diff_subs: std::collections::HashMap::new(),
            diff_seq: 0,
            git_panels: std::collections::HashMap::new(),
            git_subs: std::collections::HashMap::new(),
            git_seq: 0,
            subagent_tabs: std::collections::HashMap::new(),
            subagent_seq: 0,
            process_logs: std::collections::HashMap::new(),
            process_log_seq: 0,
            turn_reviews: std::collections::HashMap::new(),
            turn_review_seq: 0,
            turn_review_id: None,
            right_tabs: std::collections::HashMap::new(),
            right_tab_drag: None,
            right_tab_scroll: gpui::ScrollHandle::new(),
            file_tree: None,
            file_tree_visible: true,
            file_tree_tween: None,
            file_state: FileStateMap::default(),
            file_viewers_sub: std::collections::HashMap::new(),
            _file_tree_expansion: None,
            file_menu: popover::Popup::default(),
            file_lookup: None,
            file_op_dialog: None,
            file_op_epoch: 0,
            file_cut: None,
            file_trash_confirm: None,
            dirty_file_close: None,
            dirty_space_close: None,
            closing_after_save: std::collections::HashSet::new(),
            lifecycle_attached: false,
            _file_tree_events: None,
            file_seq: 0,
            route,
            settings_section: boot_settings,
            settings_dialog_focus: cx.focus_handle(),
            settings_focus_pending: boot_settings.is_some(),
            nav,
            mcp_page: None,
            archived_page: None,
            appearance_page: None,
            shortcuts_page: None,
            providers_page: None,
            providers_sub: None,
            skills_page: None,
            general_page: None,
            general_sub: None,
            mcp_sub: None,
            usage_page: None,
            chat_manager_page: None,
            chat_manager_sub: None,
            scheduled_page: None,
            scheduled_sub: None,
            shortcuts_sub: None,
            chat_menu: popover::Popup::default(),
            menu_bar: popover::Popup::default(),
            chat_copy_task: None,
            rename_dialog: None,
            delete_confirm: None,
            restore_confirm: None,
            rewind_confirm: None,
            rewind_epoch: 0,
            update_dialog: false,
            about_dialog: false,
            archive_confirm: None,
            space_menu: popover::Popup::default(),
            rename_space_dialog: None,
            delete_space_confirm: None,
            add_space: None,
            new_chat_picker: None,
            spaces_menu: popover::Popup::default(),
            sidebar_view_menu: popover::Popup::default(),
            sidebar_view_trigger_focus: cx.focus_handle().tab_stop(true),
            sidebar_scroll: gpui::ScrollHandle::new(),
            space_boot_applied: false,
            holt_notices: Vec::new(),
            next_holt_notice_id: 0,
            mutate_task: None,
            boot,
            settings,
            panels: SessionPanels::default(),
            active_chat: initial_chat,
            sidebar_prev_order: Vec::new(),
            sidebar_resort: std::collections::HashMap::new(),
            sidebar_new_keys: std::collections::HashSet::new(),
            resort_epoch: 0,
            sidebar_drag: None,
            sidebar_drag_geometry: None,
            session_row_hover: SessionRowHover::default(),
            was_window_active: false,
            debug_dialog,
            debug_gate,
            debug_upload,
            sidebar_tween: None,
            right_tween: None,
            right_takeover_content_tween: None,
            main_takeover_tween: None,
            right_pane_expanded: false,
            viewport_width: 1280.0,
            terminal_tween: None,
            fullscreen: None,
            titlebar_tween: None,
            titlebar_should_move: false,
            linux_captions: None,
            button_layout_sub: None,
            terminal_tween_task: None,
            terminal_drag_anchor: None,
            reduced_motion: false,
            motion_active: std::cell::Cell::new(false),
            focus_sub: None,
            activation_sub: None,
            _window_geometry: None,
            _ticker: ticker,
            _state_observation: observation,
            _composer_events: composer_events,
            _transcript_events: transcript_events,
        }
    }

    /// Keep the latest restore size in the central settings store. GPUI's
    /// maximized and fullscreen bounds carry the windowed restore size too.
    pub(crate) fn observe_window_geometry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self._window_geometry = Some(cx.observe_window_bounds(window, |_, window, cx| {
            let size = window.inner_window_bounds().get_bounds().size;
            let width = f32::from(size.width);
            let height = f32::from(size.height);
            settings::update(SavePolicy::Debounced, cx, |settings| {
                settings.window_width = width;
                settings.window_height = height;
            });
        }));
    }

    // ---- state changes ----

    fn on_state_changed(&mut self, state: &Entity<AppState>, cx: &mut Context<Self>) {
        // A Space's persisted file navigation restores the first time the
        // selection lands on it (ticket 05); later frames are no-ops.
        if let Some(space) = self.file_space_key(cx) {
            self.restore_file_navigation_if_needed(&space, cx);
        }
        if let Some(notice) = state.update(cx, |state, _| state.take_deep_link_notice()) {
            self.push_holt_notice(HoltNoticeKind::Plain, notice.into(), cx);
        }
        // Capture knob: the add-space palette opens as soon as it is requested.
        if self.debug_dialog.as_deref() == Some("add-space") {
            self.debug_dialog = None;
            self.open_add_space(cx);
        }
        // Capture knob: pop the requested dialog once chats have landed.
        if let Some(which) = self.debug_dialog.clone()
            && let Some(first) = state.read(cx).chats.first().map(|c| c.id.clone())
        {
            self.debug_dialog = None;
            match which.as_str() {
                "rename" => self.open_rename_chat(first, cx),
                "delete" => {
                    self.delete_confirm = Some(first);
                }
                _ => {}
            }
        }
        // Capture knob: `HOLT_DEMO_UPLOAD=<pct>:<image path>` — once a chat
        // is selected, push a fake sending echo carrying that image as a
        // pending attachment and freeze upload progress at <pct>, so the
        // thumbnail progress ring can be styled/screenshotted (a real upload
        // is too fast to pause).
        if let Some(spec) = self.debug_upload.clone()
            && let Some(chat_id) = state.read(cx).selected_chat.clone()
        {
            self.debug_upload = None;
            if let Some((pct, img_path)) = spec.split_once(':')
                && let Ok(pct) = pct.parse::<u64>()
                && std::path::Path::new(img_path).is_file()
            {
                let pending_path = img_path.to_string();
                let text = crate::attachments::with_attachments(
                    "Here is the screenshot of the bug.",
                    std::slice::from_ref(&pending_path),
                );
                let echo = holt_doc::SessionMessageEntry {
                    id: "demo-upload-echo".into(),
                    role: holt_doc::MessageRole::User,
                    parts: vec![holt_doc::MessagePart::Text {
                        id: "t0".into(),
                        text,
                    }],
                    created_at: chrono::Utc::now().timestamp_millis(),
                    device_id: "local".into(),
                    status: None,
                    continuation_of: None,
                };
                state.update(cx, |s, cx| {
                    s.push_echo(&chat_id, echo);
                    s.begin_upload_progress(
                        100,
                        std::sync::Arc::new(std::sync::atomic::AtomicU64::new(pct)),
                    );
                    cx.notify();
                });
            }
        }
        // Boot: restore the last selected space once the first spaces frame
        // lands (a still-existing row wins over the auto-selected first one;
        // the boot-auto-selected chat's own space wins over both — selecting a
        // chat implies its space, which `select_chat` already applied).
        if !self.space_boot_applied && !state.read(cx).spaces.is_empty() {
            self.space_boot_applied = true;
            if state.read(cx).selected_chat.is_none() {
                // A set sidebar filter is an explicit standing choice — the
                // canvas defaults (project) follow it. Otherwise the last
                // selected project stands.
                let exists = |id: &String| state.read(cx).space_row(id).is_some();
                let filter = self.settings.space_filter.clone().filter(exists);
                let target = filter.or_else(|| self.settings.last_space_id.clone().filter(exists));
                if target.is_some() {
                    state.update(cx, |s, cx| s.select_space(target.unwrap(), cx));
                }
            }
        }
        // Persist the selected space (the new-tab fallback under "All").
        {
            let selected_space = state.read(cx).selected_space.clone();
            if selected_space != self.settings.last_space_id && selected_space.is_some() {
                self.settings.last_space_id = selected_space;
                self.schedule_save(cx);
            }
        }
        // Boot landing: the most recent session once the first chats frame
        // syncs (manual selection wins). The boot pick is not a navigation:
        // it must not reveal — and so re-expand — its project.
        let boot_selected = self.boot_select_chat(cx);
        // Heal a dangling sidebar filter (space deleted, possibly elsewhere):
        // fall back to "All" rather than filtering everything out.
        if state.read(cx).spaces_synced
            && let Some(filter) = self.settings.space_filter.clone()
            && state.read(cx).space_row(&filter).is_none()
        {
            self.settings.space_filter = None;
            self.schedule_save(cx);
        }
        // Chat switch: restore THAT chat's panel state (per-session open flags;
        // snap, no tween — the panels belong to the destination chat).
        let selected = state.read(cx).selected_chat.clone().unwrap_or_default();
        if selected != self.active_chat {
            self.rewind_epoch = self.rewind_epoch.wrapping_add(1);
            self.rewind_confirm = None;
            self.active_chat = selected;
            if !self.active_chat.is_empty() && !boot_selected {
                let chat_id = self.active_chat.clone();
                self.reveal_chat_in_sidebar(&chat_id, cx);
            }
            // Route history: a chat switch is a navigation. The very first
            // selection off the untouched boot canvas REPLACES that entry —
            // holt's `/` route redirected into the last-used chat, leaving no
            // dead Back target. Walking history lands here too, but the
            // destination already equals `current()`, so the push dedups.
            if matches!(self.route, Route::Chat) {
                let entry = NavEntry::Chat(self.active_chat.clone());
                if self.nav.len() == 1 && *self.nav.current() == NavEntry::Chat(String::new()) {
                    self.nav.replace(entry);
                } else {
                    self.nav.push(entry);
                }
            }
            self.right_tween = None;
            self.right_takeover_content_tween = None;
            self.main_takeover_tween = None;
            self.terminal_tween = None;
            let panels = self.panels.get(&self.panel_key(cx));
            if let Some(panel) = self.terminal.clone() {
                panel.update(cx, |panel, cx| {
                    panel.set_resize_suspended(false);
                    panel.set_open(panels.terminal_open, cx);
                });
            }
            if panels.changes_open
                && let RightSurface::Diff(id) = self.resolved_right_active(cx)
                && let Some(changes) = self.diffs.get(&id).cloned()
            {
                changes.update(cx, |changes, cx| changes.ensure_content(cx));
            }
        }
        self.reconcile_process_logs(cx);
    }

    // ---- layout state ----

    /// Does the selected space's folder have git? Owner-stamped and synced —
    /// gates the Changes pane, its toggle, and Cmd-B with zero RPCs.
    fn space_git_detected(&self, cx: &App) -> bool {
        self.state.read(cx).selected_space_git()
    }

    /// The empty right-pane picker explains a missing Git / Diff choice only
    /// once the selected space row is present and stamped not-git. A missing
    /// row stays silent so a git folder never flashes the note while spaces
    /// are still loading.
    fn picker_shows_non_git_note(&self, cx: &App) -> bool {
        self.file_space_key(cx).is_some()
            && self
                .state
                .read(cx)
                .selected_space_row()
                .is_some_and(|space| !space.git_detected)
    }

    /// The current chat's changes-pane flag (per-session, in-memory), gated on
    /// the space having git at all: a stale per-chat open flag must not reopen
    /// the pane after switching into a non-git space.
    /// The per-session panel key. The new-chat canvas (no selection) keys per
    /// SPACE — one shared "" key made a canvas toggle read as global state
    /// (user report).
    fn panel_key(&self, cx: &App) -> String {
        if self.active_chat.is_empty() {
            crate::terminal::panel::canvas_terminal_key(
                self.state.read(cx).selected_space.as_deref(),
            )
        } else {
            self.active_chat.clone()
        }
    }

    fn terminal_panel(&mut self, cx: &mut Context<Self>) -> Entity<TerminalPanel> {
        if let Some(terminal) = &self.terminal {
            return terminal.clone();
        }
        let terminal = cx.new(|cx| TerminalPanel::new(self.state.clone(), cx));
        self.terminal = Some(terminal.clone());
        terminal
    }

    /// Publish this view's working copy to the central settings store. The
    /// store owns the single debounce task and the only production writer.
    /// Merge ONLY the fields this view owns — a whole-record replace would
    /// let a stale Shell snapshot roll back choices another writer persisted
    /// seconds ago (notification toggles, disabled skills, file navigation).
    fn schedule_save(&mut self, cx: &mut Context<Self>) {
        self.settings.appearance = crate::appearance::mode(cx);
        self.settings.theme_selection = crate::appearance::themes(cx);
        self.settings.accent = crate::appearance::accent(cx);
        self.settings.surface = crate::appearance::surface(cx);
        self.settings.ui_font_family = crate::typography::requested(cx);
        self.settings.ui_font_size = crate::typography::font_size(cx);
        let sorted = |values: &std::collections::HashSet<String>| {
            let mut values = values.iter().cloned().collect::<Vec<_>>();
            values.sort();
            values
        };
        self.settings.sidebar_collapsed_groups = sorted(&self.sidebar_collapsed_groups);
        self.settings.sidebar_expanded_projects = sorted(&self.sidebar_expanded_projects);
        let owned = ShellSettingsFields::capture(&self.settings);
        settings::update(SavePolicy::Debounced, cx, move |current| {
            owned.apply(current);
        });
    }

    fn retry_engine(&mut self, cx: &mut Context<Self>) {
        AppState::bootstrap(self.state.clone(), self.boot.clone(), cx);
    }

    // ---- routes / settings ----

    /// Close the session-row context menu through the exit animation.
    fn close_chat_menu(&mut self, cx: &mut Context<Self>) {
        if self.chat_menu.begin_close() {
            popover::reap_popup(cx, |shell: &mut Self| &mut shell.chat_menu);
            cx.notify();
        }
    }

    fn copy_holt_chat_link(&mut self, chat_id: &str, cx: &mut Context<Self>) {
        let link = {
            let state = self.state.read(cx);
            crate::links::workspace_locator(
                state.workspace_scope,
                state.auth.as_ref(),
                state.local_device_id.as_deref(),
            )
            .map(|workspace| crate::links::holt_chat_link(chat_id, &workspace))
        };
        if let Some(link) = link {
            cx.write_to_clipboard(ClipboardItem::new_string(link));
            self.push_holt_notice(
                HoltNoticeKind::Success,
                t!("shell_chrome.chat_link.copied").into(),
                cx,
            );
        } else {
            self.push_holt_notice(
                HoltNoticeKind::Warning,
                t!("shell_chrome.chat_link.not_ready").into(),
                cx,
            );
        }
        self.close_chat_menu(cx);
        cx.notify();
    }

    /// Report a providers-page failure through the shared toast stack.
    fn show_provider_error(&mut self, message: SharedString, cx: &mut Context<Self>) {
        self.push_holt_notice(HoltNoticeKind::Error, message, cx);
    }

    fn open_settings(&mut self, section: SettingsSection, cx: &mut Context<Self>) {
        if section != SettingsSection::Providers
            && let Some(page) = self.providers_page.as_ref()
        {
            page.update(cx, |page, cx| page.clear_revealed(cx));
        }
        // Recreate per visit: the page's ListProvideres load re-probes which
        // CLIs are installed, so installing one shows up on the next open.
        if section == SettingsSection::Providers {
            self.providers_page = None;
        }
        // Same freshness for Skills: the page's ListSkills rescan reflects
        // filesystem changes since the last visit without a restart.
        if section == SettingsSection::Skills {
            self.skills_page = None;
        }
        // Same for General: the title-settings read picks up provider key and
        // model changes since the last visit.
        if section == SettingsSection::General {
            self.general_page = None;
        }
        let opening = self.settings_section.is_none();
        self.settings_section = Some(section);
        if opening {
            self.settings_focus_pending = true;
        }
        self.close_chat_menu(cx);
        self.close_nav_menu(cx);
        self.close_menu_bar(cx);
        cx.notify();
    }

    /// Open the usage page (⌘-less: the sidebar's chart icon). Recreates the
    /// page per visit — the aggregate is re-queried on every entry, so a
    /// refresh elsewhere in the app shows up without a restart.
    fn open_usage(&mut self, cx: &mut Context<Self>) {
        self.dismiss_settings_overlay(cx);
        self.usage_page = None;
        self.route = Route::Usage;
        self.nav.push(NavEntry::Usage);
        self.close_chat_menu(cx);
        self.close_nav_menu(cx);
        self.close_menu_bar(cx);
        cx.notify();
    }

    /// Open the Chat manager page (⌘⇧M / the titlebar nav menu).
    /// Pressing the shortcut again on the page walks back to wherever the
    /// user came from.
    fn open_chat_manager(&mut self, cx: &mut Context<Self>) {
        if matches!(self.route, Route::ChatManager) {
            self.navigate_back(cx);
            return;
        }
        self.dismiss_settings_overlay(cx);
        self.route = Route::ChatManager;
        self.nav.push(NavEntry::ChatManager);
        self.reveal_chat_manager(cx);
        self.close_chat_menu(cx);
        self.close_nav_menu(cx);
        self.close_menu_bar(cx);
        cx.notify();
    }

    /// Re-land keyboard focus on a cached Chat manager page.
    fn reveal_chat_manager(&mut self, cx: &mut Context<Self>) {
        if let Some(page) = &self.chat_manager_page {
            page.update(cx, |page, cx| page.reveal(cx));
        }
    }

    /// The Chat manager page, created on first use. Row clicks navigate via
    /// the page's OpenChat event.
    fn chat_manager_page(&mut self, cx: &mut Context<Self>) -> Entity<ChatManagerPage> {
        if let Some(page) = &self.chat_manager_page {
            return page.clone();
        }
        let state = self.state.clone();
        let page = cx.new(|cx| ChatManagerPage::new(state, cx));
        self.chat_manager_sub = Some(cx.subscribe(
            &page,
            |this: &mut Shell, _, event: &ChatManagerEvent, cx| match event {
                ChatManagerEvent::OpenChat(chat_id) => this.open_chat(chat_id.clone(), cx),
            },
        ));
        self.chat_manager_page = Some(page.clone());
        page
    }

    /// Show the Scheduled page from the titlebar nav menu.
    pub(super) fn open_scheduled(&mut self, cx: &mut Context<Self>) {
        self.dismiss_settings_overlay(cx);
        self.route = Route::Scheduled;
        self.nav.push(NavEntry::Scheduled);
        self.reveal_scheduled(cx);
        self.close_chat_menu(cx);
        self.close_nav_menu(cx);
        self.close_menu_bar(cx);
        cx.notify();
    }

    /// The Scheduled page editing `routine_id`.
    pub(super) fn open_routine(&mut self, routine_id: String, cx: &mut Context<Self>) {
        self.open_scheduled(cx);
        let page = self.scheduled_page(cx);
        page.update(cx, |page, cx| page.edit_routine(&routine_id, cx));
    }

    /// Re-land keyboard focus on a cached Scheduled page.
    fn reveal_scheduled(&mut self, cx: &mut Context<Self>) {
        if let Some(page) = &self.scheduled_page {
            page.update(cx, |page, cx| page.reveal(cx));
        }
    }

    /// The Scheduled page, created on first use. Run now lands on the run
    /// Chat via the page's OpenChat event.
    fn scheduled_page(&mut self, cx: &mut Context<Self>) -> Entity<ScheduledPage> {
        if let Some(page) = &self.scheduled_page {
            return page.clone();
        }
        let state = self.state.clone();
        let pickers = self.composer.read(cx).pickers().clone();
        let page = cx.new(|cx| ScheduledPage::new(state, pickers, cx));
        self.scheduled_sub = Some(cx.subscribe(
            &page,
            |this: &mut Shell, _, event: &ScheduledEvent, cx| match event {
                ScheduledEvent::OpenChat(chat_id) => this.open_chat(chat_id.clone(), cx),
            },
        ));
        self.scheduled_page = Some(page.clone());
        page
    }

    fn close_settings(&mut self, cx: &mut Context<Self>) {
        if self.settings_section.is_none() {
            return;
        }
        self.dismiss_settings_overlay(cx);
        cx.notify();
    }

    /// The Providers page, created on first use per visit.
    fn providers_page(&mut self, cx: &mut Context<Self>) -> Entity<ProvidersPage> {
        if let Some(page) = &self.providers_page {
            return page.clone();
        }
        let state = self.state.clone();
        let page = cx.new(|cx| ProvidersPage::new(state, cx));
        // Action failures surface as the shell's window-top error
        // alert, not inside the page.
        self.providers_sub = Some(cx.subscribe(
            &page,
            |this: &mut Shell, _, event: &ProvidersPageEvent, cx| match event {
                ProvidersPageEvent::Error(message) => {
                    this.show_provider_error(message.clone(), cx);
                }
                ProvidersPageEvent::Saved(message) => {
                    this.push_holt_notice(
                        crate::shell::HoltNoticeKind::Success,
                        message.clone(),
                        cx,
                    );
                }
            },
        ));
        self.providers_page = Some(page.clone());
        page
    }

    /// Settings → Providers opened on one provider: its organization
    /// expanded on that variant once the list loads.
    pub(super) fn open_provider_settings(&mut self, provider_id: String, cx: &mut Context<Self>) {
        self.open_settings(SettingsSection::Providers, cx);
        self.providers_page(cx)
            .update(cx, |page, cx| page.focus_provider(provider_id, cx));
    }

    /// Lazily create the entity for a settings section and return it renderable.
    fn settings_outlet(&mut self, section: SettingsSection, cx: &mut Context<Self>) -> AnyElement {
        match section {
            SettingsSection::Providers => self.providers_page(cx).into_any_element(),
            SettingsSection::Appearance => {
                if self.appearance_page.is_none() {
                    self.appearance_page = Some(cx.new(AppearancePage::new));
                }
                match &self.appearance_page {
                    Some(page) => page.clone().into_any_element(),
                    None => Empty.into_any_element(),
                }
            }
            SettingsSection::Shortcuts => {
                if self.shortcuts_page.is_none() {
                    let state = self.state.clone();
                    let keymap = self.settings.keymap.clone();
                    let page = cx.new(|cx| ShortcutsPage::new(state, keymap, cx));
                    // Persist + re-apply the keymap whenever the page changes it.
                    self.shortcuts_sub = Some(cx.subscribe(
                        &page,
                        |this: &mut Shell, _, event: &ShortcutsEvent, cx| {
                            let ShortcutsEvent::Changed(keymap) = event;
                            this.settings.keymap = keymap.clone();
                            apply_keymap(cx, keymap);
                            this.schedule_save(cx);
                            cx.notify();
                        },
                    ));
                    self.shortcuts_page = Some(page);
                }
                match &self.shortcuts_page {
                    Some(page) => page.clone().into_any_element(),
                    None => Empty.into_any_element(),
                }
            }
            SettingsSection::Archived => {
                if self.archived_page.is_none() {
                    let state = self.state.clone();
                    self.archived_page = Some(cx.new(|cx| ArchivedPage::new(state, cx)));
                }
                match &self.archived_page {
                    Some(page) => page.clone().into_any_element(),
                    None => Empty.into_any_element(),
                }
            }
            SettingsSection::Skills => {
                if self.skills_page.is_none() {
                    let state = self.state.clone();
                    self.skills_page =
                        Some(cx.new(|cx| crate::settings::skills::SkillsPage::new(state, cx)));
                }
                match &self.skills_page {
                    Some(page) => page.clone().into_any_element(),
                    None => Empty.into_any_element(),
                }
            }
            SettingsSection::General => {
                if self.general_page.is_none() {
                    let state = self.state.clone();
                    let page = cx.new(|cx| crate::settings::general::GeneralPage::new(state, cx));
                    // Manual update checks land in the shell: the dialog
                    // and the notice chips live here, not in the page.
                    self.general_sub = Some(cx.subscribe(
                        &page,
                        |this: &mut Shell,
                         _,
                         event: &crate::settings::general::GeneralPageEvent,
                         cx| {
                            this.handle_general_page_event(event.clone(), cx);
                        },
                    ));
                    self.general_page = Some(page);
                }
                match &self.general_page {
                    Some(page) => page.clone().into_any_element(),
                    None => Empty.into_any_element(),
                }
            }
            SettingsSection::Mcp => {
                if self.mcp_page.is_none() {
                    let state = self.state.clone();
                    let page = cx.new(|cx| crate::settings::mcp::McpPage::new(state, cx));
                    // The page's failures and results surface in the shell's
                    // toast stack — the page itself never grows an error
                    // line.
                    self.mcp_sub = Some(cx.subscribe(
                        &page,
                        |this: &mut Shell, _, event: &crate::settings::mcp::McpPageEvent, cx| {
                            use crate::settings::mcp::McpPageEvent;
                            match event {
                                McpPageEvent::Error(message) => this.push_holt_notice(
                                    HoltNoticeKind::Error,
                                    message.clone(),
                                    cx,
                                ),
                                McpPageEvent::Success(message) => this.push_holt_notice(
                                    HoltNoticeKind::Success,
                                    message.clone(),
                                    cx,
                                ),
                            }
                        },
                    ));
                    self.mcp_page = Some(page);
                }
                match &self.mcp_page {
                    Some(page) => page.clone().into_any_element(),
                    None => Empty.into_any_element(),
                }
            }
        }
    }

    /// The usage page, created on first use per visit.
    fn usage_outlet(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if self.usage_page.is_none() {
            let state = self.state.clone();
            self.usage_page = Some(cx.new(|cx| crate::settings::usage::UsagePage::new(state, cx)));
        }
        match &self.usage_page {
            Some(page) => page.clone().into_any_element(),
            None => Empty.into_any_element(),
        }
    }

    // ---- sidebar mutations ----

    /// Fire a Mutate op; failures surface in the sidebar notice strip.
    fn mutate(&mut self, params: serde_json::Value, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.push_holt_notice(
                HoltNoticeKind::Error,
                crate::state::engine_not_connected().into(),
                cx,
            );
            cx.notify();
            return;
        };
        self.mutate_task = Some(cx.spawn(async move |this, cx| {
            if let Err(err) = engine.client().call(methods::MUTATE, params).await {
                this.update(cx, |shell, cx| {
                    shell.push_holt_notice(HoltNoticeKind::Error, format!("{err}").into(), cx);
                    cx.notify();
                })
                .ok();
            }
        }));
    }

    fn open_rename_chat(&mut self, chat_id: String, cx: &mut Context<Self>) {
        self.close_chat_menu(cx);
        let current = self
            .state
            .read(cx)
            .chats
            .iter()
            .find(|c| c.id == chat_id)
            .and_then(|c| c.title.clone())
            .unwrap_or_default();
        let input =
            cx.new(|cx| ComposerInput::new(t!("shell_chrome.rename_dialog.placeholder"), cx));
        input.update(cx, |input, cx| input.set_text(current, cx));
        let events = cx.subscribe(&input, |this: &mut Shell, _, event, cx| {
            if matches!(event, ComposerInputEvent::Submitted) {
                this.submit_rename_chat(cx);
            }
        });
        self.rename_dialog = Some(RenameChatDialog {
            chat_id,
            input,
            focus_pending: true,
            _events: events,
        });
        cx.notify();
    }

    fn submit_rename_chat(&mut self, cx: &mut Context<Self>) {
        let Some(dialog) = self.rename_dialog.take() else {
            return;
        };
        let title = dialog.input.read(cx).text().trim().to_string();
        if !title.is_empty() {
            self.mutate(
                serde_json::json!({ "op": "renameChat", "chatId": dialog.chat_id, "title": title }),
                cx,
            );
        }
        cx.notify();
    }

    /// Ask before archiving: the confirm dialog holds the chat id until the
    /// user commits (Cancel or navigating away drops it).
    pub(super) fn request_archive_chat(&mut self, chat_id: String, cx: &mut Context<Self>) {
        self.close_chat_menu(cx);
        self.archive_confirm = Some(chat_id);
        cx.notify();
    }

    fn confirm_archive_chat(&mut self, chat_id: String, cx: &mut Context<Self>) {
        self.archive_confirm = None;
        self.set_chat_archived(chat_id, true, cx);
    }

    /// The Archive session shortcut. With no chat open, or with an already
    /// archived one, it does nothing — the shortcut archives, it never
    /// unarchives.
    fn archive_selected_chat(&mut self, cx: &mut Context<Self>) {
        let Some(chat_id) = self
            .state
            .read(cx)
            .archivable_selected_chat()
            .map(str::to_string)
        else {
            return;
        };
        self.request_archive_chat(chat_id, cx);
    }

    pub(super) fn set_chat_archived(
        &mut self,
        chat_id: String,
        archived: bool,
        cx: &mut Context<Self>,
    ) {
        self.close_chat_menu(cx);
        self.mutate(
            serde_json::json!({ "op": "setChatArchived", "chatId": chat_id, "archived": archived }),
            cx,
        );
        cx.notify();
    }

    /// Sidebar placement (glossary "Pinned (a chat)"): the flag lives on the
    /// chat's record, so it syncs like archived. Placement only — it gates
    /// nothing, and it is reversible, so no confirm.
    pub(super) fn set_chat_pinned(
        &mut self,
        chat_id: String,
        pinned: bool,
        cx: &mut Context<Self>,
    ) {
        self.close_chat_menu(cx);
        self.mutate(
            serde_json::json!({ "op": "setChatPinned", "chatId": chat_id, "pinned": pinned }),
            cx,
        );
        cx.notify();
    }

    /// A jump shortcut: open the sidebar row at `slot`. A slot past the end of
    /// a short list does nothing. Reads the DISPLAYED order — sort and
    /// grouping view options permute the list, and the chip on a row must
    /// name the key that opens it.
    fn jump_to_session(&mut self, slot: usize, cx: &mut Context<Self>) {
        let Some(chat_id) = self.sidebar_visible_order(cx).into_iter().nth(slot) else {
            return;
        };
        // Same path a click on that row takes.
        self.open_chat(chat_id, cx);
    }

    /// Whether an overlay that owns the keyboard is up — the add-space
    /// palette, the find-file palette, or a composer picker popover (model
    /// selector, traits, repo, branch…). Session-nav shortcuts
    /// (cycle/jump/archive) go quiet underneath one: gpui runs a matched
    /// binding before any `on_key_down`, so an unguarded jump would switch
    /// sessions UNDER the open popover, stranding it over a session the user
    /// never picked.
    pub(super) fn overlay_owns_keyboard(&self, cx: &App) -> bool {
        self.settings_open()
            || self.chat_menu.get().is_some()
            || self.add_space.is_some()
            || self.new_chat_picker.is_some()
            || self.file_lookup.is_some()
            || self.composer.read(cx).pickers().read(cx).is_open()
    }

    /// Track the held modifiers so the sidebar can show its jump hints. Only a
    /// change in visibility repaints — modifier traffic is otherwise constant.
    fn on_modifiers_changed(&mut self, event: &ModifiersChangedEvent, cx: &mut Context<Self>) {
        let mods = &event.modifiers;
        let primary = if cfg!(target_os = "macos") {
            mods.platform
        } else {
            mods.control
        };
        // No hints while an overlay owns the keyboard — the jumps they
        // advertise are suppressed there.
        let visible = matches!(self.route, Route::Chat)
            && !self.overlay_owns_keyboard(cx)
            && jump_hints_visible(&self.settings.keymap, primary, mods.alt, mods.shift);
        self.set_jump_hints(visible, cx);
    }

    pub(super) fn set_jump_hints(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.jump_hints != visible {
            self.jump_hints = visible;
            cx.notify();
        }
    }

    fn delete_chat(&mut self, chat_id: String, cx: &mut Context<Self>) {
        self.delete_confirm = None;
        if self.state.read(cx).selected_chat.as_deref() == Some(chat_id.as_str()) {
            self.state.update(cx, |s, cx| s.select_chat(None, cx));
        }
        self.composer
            .update(cx, |composer, cx| composer.purge_chat(&chat_id, cx));
        self.mutate(
            serde_json::json!({ "op": "deleteChat", "chatId": chat_id }),
            cx,
        );
        cx.notify();
    }

    // ---- render pieces ----

    /// Floating layers owned by the shell: context menus and edit dialogs.
    fn render_overlays(
        &mut self,
        viewport: gpui::Size<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let theme = Theme::of(cx).clone();
        let mut overlays: Vec<AnyElement> = Vec::new();

        overlays.extend(self.render_chat_menu(viewport, window, cx));

        if let Some(dialog) = &mut self.rename_dialog {
            if std::mem::take(&mut dialog.focus_pending) {
                window.focus(&dialog.input.focus_handle(cx), cx);
            }
            let input = dialog.input.clone();
            let card = popover::dialog_card(&theme)
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    this.rename_dialog = None;
                    cx.notify();
                }))
                .on_key_down(cx.listener(|this, ev: &gpui::KeyDownEvent, _, cx| {
                    if ev.keystroke.key == "escape" {
                        this.rename_dialog = None;
                        cx.notify();
                    }
                }))
                .child(popover::dialog_title(
                    &theme,
                    &t!("shell_chrome.rename_dialog.title"),
                ))
                .child(
                    div()
                        .mt(px(12.0))
                        .child(popover::dialog_field(input.into_any_element())),
                )
                .child(
                    div()
                        .mt(px(16.0))
                        .flex()
                        .flex_row()
                        .justify_end()
                        .gap(px(8.0))
                        .child(
                            popover::btn_ghost(
                                &theme,
                                &t!("shell_chrome.common.cancel"),
                                "rename-chat-cancel",
                            )
                            .id("rename-chat-cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.rename_dialog = None;
                                cx.notify();
                            })),
                        )
                        .child(
                            popover::btn_primary(&theme, &t!("shell_chrome.rename_dialog.confirm"))
                                .id("rename-chat-save")
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.submit_rename_chat(cx)),
                                ),
                        ),
                )
                .into_any_element();
            overlays.push(popover::modal("rename-chat-dialog", viewport, card));
        }

        overlays.extend(self.render_space_overlays(viewport, window, cx));
        if let Some(overlay) = self.render_add_space_overlay(viewport, window, cx) {
            overlays.push(overlay);
        }
        if let Some(overlay) = self.render_new_chat_picker_overlay(viewport, window, cx) {
            overlays.push(overlay);
        }
        overlays.extend(self.render_file_draft_overlays(viewport, window, cx));
        overlays.extend(self.render_file_menu_overlay(viewport, window, cx));
        if let Some(overlay) = self.render_file_lookup_overlay(viewport, window, cx) {
            overlays.push(overlay);
        }

        if let Some((chat_id, message_id)) = self.restore_confirm.clone() {
            match self
                .state
                .read(cx)
                .turn_change_sets
                .get(&message_id)
                .map(|set| set.files.clone())
            {
                Some(files) => {
                    let (title, question) = crate::turn_review::restore_question(&files, None);
                    overlays.push(crate::turn_review::restore_dialog(
                        &theme,
                        viewport,
                        title,
                        question,
                        cx.listener(|this, _, _, cx| {
                            this.restore_confirm = None;
                            cx.notify();
                        }),
                        cx.listener(|this, _, _, cx| {
                            this.restore_confirm = None;
                            cx.notify();
                        }),
                        cx.listener(move |this, _, _, cx| {
                            this.restore_confirm = None;
                            this.restore_turn_changes(chat_id.clone(), message_id.clone(), cx);
                        }),
                    ));
                }
                None => self.restore_confirm = None,
            }
        }

        let selected_chat = self.state.read(cx).selected_chat.clone();
        if self
            .rewind_confirm
            .as_ref()
            .is_some_and(|confirm| selected_chat.as_deref() != Some(confirm.chat_id.as_str()))
        {
            self.rewind_confirm = None;
        }
        if let Some(confirm) = self.rewind_confirm.clone() {
            let (title, question, can_confirm) = crate::rewind::rewind_question(&confirm.plan);
            overlays.push(crate::rewind::rewind_dialog(
                &theme,
                viewport,
                title,
                question,
                cx.listener(|this, _, _, cx| {
                    this.rewind_confirm = None;
                    cx.notify();
                }),
                cx.listener(|this, _, _, cx| {
                    this.rewind_confirm = None;
                    cx.notify();
                }),
                can_confirm.then(|| {
                    cx.listener(move |this, _, _, cx| {
                        this.rewind_confirm = None;
                        this.apply_rewind(
                            confirm.chat_id.clone(),
                            confirm.message_text.clone(),
                            confirm.plan.plan_id.clone(),
                            this.rewind_epoch,
                            cx,
                        );
                    })
                }),
            ));
        }

        if let Some(dialog) = self.render_update_dialog(&theme, viewport, cx) {
            overlays.push(dialog);
        }

        if let Some(dialog) = self.render_about_dialog(&theme, viewport, cx) {
            overlays.push(dialog);
        }

        if let Some(dialog) = self.render_settings_dialog(viewport, window, cx) {
            overlays.push(dialog);
        }

        if let Some(chat_id) = self.delete_confirm.clone() {
            let title = transcript::single_line(
                &self
                    .state
                    .read(cx)
                    .chats
                    .iter()
                    .find(|c| c.id == chat_id)
                    .and_then(|c| c.title.clone())
                    .unwrap_or_else(|| t!("shell_chrome.session.default_title").into_owned()),
            );
            let card = popover::dialog_card(&theme)
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    this.delete_confirm = None;
                    cx.notify();
                }))
                .child(popover::dialog_title(
                    &theme,
                    &t!("shell_chrome.delete_dialog.title"),
                ))
                .child(div().mt(px(6.0)).child(popover::dialog_body(
                    &theme,
                    t!("shell_chrome.delete_dialog.body", title = title),
                )))
                .child(
                    div()
                        .mt(px(16.0))
                        .flex()
                        .flex_row()
                        .justify_end()
                        .gap(px(8.0))
                        .child(
                            popover::btn_ghost(
                                &theme,
                                &t!("shell_chrome.common.cancel"),
                                "delete-chat-cancel",
                            )
                            .id("delete-chat-cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.delete_confirm = None;
                                cx.notify();
                            })),
                        )
                        .child(
                            popover::btn_danger(&theme, &t!("shell_chrome.delete_dialog.confirm"))
                                .id("delete-chat-confirm")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.delete_chat(chat_id.clone(), cx)
                                })),
                        ),
                )
                .into_any_element();
            overlays.push(popover::modal("delete-chat-dialog", viewport, card));
        }

        if let Some(chat_id) = self.archive_confirm.clone() {
            let title = transcript::single_line(
                &self
                    .state
                    .read(cx)
                    .chats
                    .iter()
                    .find(|c| c.id == chat_id)
                    .and_then(|c| c.title.clone())
                    .unwrap_or_else(|| t!("shell_chrome.session.default_title").into_owned()),
            );
            let card = popover::dialog_card(&theme)
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    this.archive_confirm = None;
                    cx.notify();
                }))
                .child(popover::dialog_title(
                    &theme,
                    &t!("shell_chrome.archive_dialog.title"),
                ))
                .child(div().mt(px(6.0)).child(popover::dialog_body(
                    &theme,
                    t!("shell_chrome.archive_dialog.body", title = title),
                )))
                .child(
                    div()
                        .mt(px(16.0))
                        .flex()
                        .flex_row()
                        .justify_end()
                        .gap(px(8.0))
                        .child(
                            popover::btn_ghost(
                                &theme,
                                &t!("shell_chrome.common.cancel"),
                                "archive-chat-cancel",
                            )
                            .id("archive-chat-cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.archive_confirm = None;
                                cx.notify();
                            })),
                        )
                        .child(
                            popover::btn_primary(
                                &theme,
                                &t!("shell_chrome.archive_dialog.confirm"),
                            )
                            .id("archive-chat-confirm")
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.confirm_archive_chat(chat_id.clone(), cx)
                                },
                            )),
                        ),
                )
                .into_any_element();
            overlays.push(popover::modal("archive-chat-dialog", viewport, card));
        }

        // Chat Controls owns the selected Chat's live Mode / Goal / Todo
        // panel. Its Titlebar icon is the only closed-state surface. A docked
        // pane keeps the panel at its seam. The sidebar being out, takeover
        // and narrow layouts hide it temporarily without changing the saved
        // open preference (the sidebar takes the icon with it); the icon's
        // active state follows the same visibility calculation. The stack
        // stays below Titlebar controls; clicking outside never dismisses it.
        let chat_controls = self.render_chat_controls(&theme, viewport, cx);
        if chat_controls.is_some() || !self.holt_notices.is_empty() {
            let pane_inset = if matches!(self.route, Route::Chat) && self.right_pane_open(cx) {
                if self.right_pane_expanded {
                    // The Chat column has no seam during takeover.
                    0.0
                } else {
                    // Use the clamped live width, not the persisted drag
                    // request, so narrow windows never push the panel into
                    // the left sidebar.
                    self.right_target(cx)
                }
            } else {
                0.0
            };
            // Window-anchored: both layers start below the WHOLE chrome band,
            // which is two rows tall on Windows.
            let top_inset = Theme::window_chrome_height() + 8.0;
            let right_inset = chat_controls::PANEL_SIDE_MARGIN + pane_inset;
            if let Some(controls) = chat_controls {
                overlays.push(top_right_overlay(
                    "chat-controls-layer",
                    viewport,
                    top_inset,
                    right_inset,
                    popover::OVERLAY_PRIORITY,
                    div().child(controls),
                ));
            }
            if !self.holt_notices.is_empty() {
                // Top-right stacked holt notices sit in their own higher-
                // priority overlay so they stay anchored at the top-right
                // corner (overlaying Chat Controls rather than sitting beneath
                // it or pushing it down). Newest stays at the bottom of the
                // stack.
                let mut stack = div().gap(px(8.0));
                for notice in &self.holt_notices {
                    let id = notice.id;
                    // Outer div satisfies `dialog_in`'s `Styled` bound; the
                    // chip itself is a `Stateful<Div>` because of the hover
                    // listener and is rendered as `AnyElement`.
                    stack = stack.child(crate::layer::glass_layer(motion::dialog_in(
                        ("holt-notice", id),
                        div().child(self.render_holt_notice(notice, &theme, cx)),
                    )));
                }
                overlays.push(top_right_overlay(
                    "holt-notice-stack",
                    viewport,
                    top_inset,
                    right_inset,
                    popover::NOTICE_PRIORITY,
                    stack,
                ));
            }
        }

        overlays
    }

    fn render_main(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme_owned = Theme::of(cx).clone();
        let theme = &theme_owned;
        let (border, text) = (theme.border, theme.text);

        // Full-page routes: just the page outlet — the label lives in the
        // unified window titlebar (render_title_bar). Pages never underlap:
        // pad below the overlaid titlebar. Settings is a dialog over the
        // current route.
        let page_outlet: Option<AnyElement> = match self.route {
            Route::Usage => Some(self.usage_outlet(cx)),
            Route::ChatManager => Some(self.chat_manager_page(cx).into_any_element()),
            Route::Scheduled => Some(self.scheduled_page(cx).into_any_element()),
            Route::Chat => None,
        };
        if let Some(outlet) = page_outlet {
            return div()
                .flex_1()
                .min_w_0()
                .h_full()
                .pt(px(Theme::chrome_top_inset()))
                .flex()
                .flex_col()
                .child(div().flex_1().min_h_0().child(outlet))
                .into_any_element();
        }

        let _ = (text, border);
        let has_selection = self.state.read(cx).selected_chat.is_some();
        // Frost signal: only a selected chat with transcript content frosts
        // the backdrop — the canvas and fresh chats read the picture sharp.
        let chat_frosted = has_selection && {
            let state = self.state.read(cx);
            !state.transcript.is_empty()
        };

        // Content outlet: a selected chat shows its transcript. With nothing
        // selected the canvas has no body of its own — the composer column
        // itself is the page (centred, see the dock below). The Home space
        // guarantees a working directory from the first boot, so there is no
        // blocking onboarding step anymore (ADR-home-space-for-project-less-chats).
        let outlet: AnyElement = if has_selection {
            self.transcript.clone().into_any_element()
        } else {
            Empty.into_any_element()
        };
        let status = has_selection.then(|| self.render_status_strip(cx));
        // The composer dock: reserved status strip (h-6, the WorkingIndicator
        // — the composer below never shifts) and the composer. A paint-time
        // canvas measures the dock
        // for next frame's transcript clearance and jump-pill anchor.
        let dock = {
            let measured = self.bottom_stack.clone();
            div()
                .flex_none()
                .relative()
                .flex()
                .flex_col()
                .child(
                    gpui::canvas(
                        move |bounds, _, _| measured.set(f32::from(bounds.size.height)),
                        |_, _, _, _| {},
                    )
                    .absolute()
                    .inset_0(),
                )
                .children(status)
                .child(self.composer.clone())
        };
        // File dropzone over the ENTIRE conversation column (transcript +
        // composer, not just the pill): dragging OS files anywhere across the
        // chat area shows the "Drop images to attach" veil; a drop stages the
        // files in the composer. GPUI derives the veil's visibility from the
        // active payload type: an internal drag such as a pane resize must
        // never be able to resurrect stale external-file hover state.
        let column = div()
            .id("chat-dropzone")
            .debug_selector(|| "chat-dropzone".into())
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            // The optional backdrop picture (settings → Appearance): painted
            // first, so transcript, glass chrome, and composer all composite
            // above it. It owns the whole column — the empty canvas reads the
            // same picture as the transcript. The picture stays sharp on an
            // empty chat and frosts once the conversation has content.
            .children(crate::chat_backdrop::element(
                &theme_owned,
                chat_frosted,
                cx,
            ));
        // Chat Controls: while the panel shows, the content narrows by the
        // panel's width at the column's right edge, so the transcript and the
        // composer dock shift left instead of scrolling under the panel. The
        // backdrop above and the drop veils below keep the whole column.
        let content = div()
            .debug_selector(|| "conversation-content".into())
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .mr(px(self.chat_controls_inset));
        // A chat docks the composer under its transcript; the empty canvas
        // centres the same dock in the column — the input IS the page. Equal
        // flex spacers above and below keep the dock on the column's middle.
        let content = if has_selection {
            let stack_h = self.bottom_stack.get();
            // An expanded workflow canvas is a spatial surface, not scrolling
            // content: it meets the chrome unfaded.
            let faded = !self.transcript.read(cx).workflow_expanded();
            let underlay = div()
                // Full-height underlay: the transcript viewport spans the
                // whole column, scrolling UNDER the titlebar above and the
                // composer stack below. Edge scrims melt the scrolled-under
                // content into the chrome (the vendored fork's per-glyph
                // EdgeFade is gone with gpui-kit). The jump pill floats
                // outside the scrims, anchored above the measured stack.
                .absolute()
                .inset_0()
                .child(div().size_full().child(outlet))
                .when(faded, |el| {
                    el.children(crate::chat_backdrop::edge_scrims(&theme_owned, stack_h))
                })
                .children(self.render_jump_to_bottom(stack_h, cx));
            content
                .child(underlay)
                // The flex_1 spacer has no id/listeners, so pointer + wheel
                // events over it fall through to the list below.
                .child(div().flex_1().min_h_0())
                .child(dock)
        } else {
            content
                .child(div().flex_1())
                .child(dock)
                .child(div().flex_1())
        };
        column
            .child(content)
            .child(
                div()
                    .invisible()
                    .absolute()
                    .inset_0()
                    .bg(theme.scrim().opacity(0.4 / 0.6))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(crate::typography::ui_rems(13.0))
                    .text_color(theme.text)
                    .child(t!("shell_chrome.dropzone.drop_images"))
                    .drag_over::<gpui::ExternalPaths>(|style, _, _, _| style.visible())
                    .on_drop(cx.listener(|this, paths: &gpui::ExternalPaths, _, cx| {
                        let paths = paths.paths().to_vec();
                        this.composer
                            .update(cx, |composer, cx| composer.add_paths(paths, cx));
                        cx.notify();
                    })),
            )
            // The same veil for entries dragged from the File sidebar
            // (ticket 09): an internal drag never triggers the
            // ExternalPaths layer above, so tree drags get their own — the
            // whole conversation column is the drop surface, matching the
            // OS-file behavior. The pill itself carries a tighter highlight
            // (composer.rs); both funnels stage the same path reference.
            .child(
                div()
                    .invisible()
                    .absolute()
                    .inset_0()
                    .bg(theme.scrim().opacity(0.4 / 0.6))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(crate::typography::ui_rems(13.0))
                    .text_color(theme.text)
                    .child(t!("shell_chrome.dropzone.drop_to_attach"))
                    .drag_over::<crate::files::tree::TreeEntryDrag>(|style, _, _, _| {
                        style.visible()
                    })
                    .on_drop(cx.listener(
                        |this, entry: &crate::files::tree::TreeEntryDrag, _, cx| {
                            this.composer.update(cx, |composer, cx| {
                                composer.add_paths(
                                    vec![std::path::PathBuf::from(entry.path.as_str())],
                                    cx,
                                );
                            });
                            cx.notify();
                        },
                    )),
            )
            .into_any_element()
    }

    /// The "↓ Scroll to bottom" pill (round-9 §3): a LABELED rounded-full
    /// chip — down-arrow glyph + 13px label on a near-opaque raised surface
    /// with a hairline — horizontally centered over the transcript column and
    /// floating a small gap above the composer. It hangs 14px below the
    /// conversation region (through the reserved h-6 status strip, whose
    /// content is left-aligned) so its bottom edge sits ~10px above the pill.
    /// Shown past the transcript's 320px threshold; 180ms fade + 2px rise in.
    /// `stack_h` is the measured bottom chrome stack the full-height
    /// transcript scrolls under — the pill anchors just above it (the -14
    /// carries the old status-strip overlap).
    fn render_jump_to_bottom(
        &mut self,
        stack_h: f32,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.transcript.read(cx).jump_button_shown() {
            return None;
        }
        Some(
            div()
                .absolute()
                .bottom(px(stack_h - 14.0))
                .left_0()
                .right(px(10.0))
                .flex()
                .justify_center()
                .child(self.jump_pill("jump-to-bottom", "jump-pill", self.transcript.clone(), cx))
                .into_any_element(),
        )
    }

    /// The jump pill itself — shared between the conversation overlay and
    /// the subagent pane so both read as one control. `anim_key`/`hover_key`
    /// must be distinct per instance (they key global animation state).
    ///
    /// Glass-forward like the composer pill it floats near: the
    /// floating-card tint ([`Theme::glass_overlay`]), hover brightening via
    /// the standard glass wash painted OVER the tint — mixing the tint TOWARD
    /// the wash would thin the pill on hover, the exact see-through regression
    /// the old opaque pill's comment warned about. Opaque appearances keep the
    /// raised-surface treatment.
    fn jump_pill(
        &self,
        anim_key: &'static str,
        hover_key: &'static str,
        transcript: Entity<Transcript>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::of(cx);
        let glass = theme.is_glass();
        let base = if glass {
            theme.glass_overlay()
        } else {
            motion::hover_blend(hover_key, theme.surface_raised, theme.surface_raised_hover)
        };
        let wash = if glass {
            motion::hover_blend(hover_key, gpui::transparent_black(), theme.glass_hover())
        } else {
            gpui::transparent_black()
        };
        let pill = div()
            .id(anim_key)
            .h(px(30.0))
            .rounded_full()
            .border_1()
            .border_color(theme.border)
            .shadow_md()
            .cursor_pointer()
            .bg(base)
            .on_hover(motion::hover_listener(hover_key))
            .on_click(cx.listener(move |_, _, _, cx| {
                transcript.update(cx, |transcript, cx| transcript.jump_to_bottom(cx));
            }))
            .child(
                // The hover wash rides an inner full-height layer so it
                // composites over the tint (a div has one bg).
                div()
                    .h_full()
                    .rounded_full()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .pl(px(11.0))
                    .pr(px(13.0))
                    .bg(wash)
                    .child(
                        div()
                            .text_size(crate::typography::ui_rems(13.0))
                            .text_color(theme.text_muted)
                            .child(SharedString::from("↓")),
                    )
                    .child(
                        div()
                            .text_size(crate::typography::ui_rems(13.0))
                            .text_color(theme.text)
                            .child(t!("shell_chrome.jump_pill.scroll_to_bottom")),
                    ),
            );
        // Layer wrap OUTSIDE the entry animation: the pill's quads and glyphs
        // share one draw order, so it always composes over the transcript
        // content scrolling under it instead of losing its washes to the
        // kind-sorted order.
        crate::layer::glass_layer(motion::dialog_in(anim_key, pill)).into_any_element()
    }

    /// Terminal dock below the conversation and right pane: a 5px height-drag handle
    /// over the panel, the whole container height-animated 200 ms on toggle.
    fn render_terminal_container(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let target = self.terminal_target(cx);
        let tween = self.terminal_tween;
        if target <= 0.0 && tween.is_none() {
            return gpui::Empty.into_any_element();
        }
        // Defensive: an open flag needs its entity (and set_open) even if
        // toggle_terminal never created one.
        if self.terminal_open(cx) && self.terminal.is_none() {
            let panel = self.terminal_panel(cx);
            panel.update(cx, |panel, cx| panel.set_open(true, cx));
        }
        let Some(panel) = self.terminal.clone() else {
            return gpui::Empty.into_any_element();
        };
        let border = Theme::of(cx).border;
        let handle_hover = Theme::of(cx).border_strong;
        let height = self.settings.terminal_height;

        let handle = div()
            .id("terminal-resize")
            .h(px(5.0))
            .w_full()
            .flex_none()
            .cursor_row_resize()
            .hover(move |s| s.bg(handle_hover))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &gpui::MouseDownEvent, _, _| {
                    this.terminal_drag_anchor =
                        Some((f32::from(event.position.y), this.settings.terminal_height));
                }),
            )
            .on_drag(TerminalResize, |_, _point: Point<gpui::Pixels>, _, cx| {
                cx.stop_propagation();
                cx.new(|_| DragGhost)
            })
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, event: &MouseUpEvent, _, cx| {
                    if event.click_count == 2 {
                        this.settings.terminal_height = TERMINAL_DEFAULT_HEIGHT;
                        this.schedule_save(cx);
                        cx.notify();
                    }
                }),
            );

        // Fixed-height inner clipped by the animated container: content never
        // reflows mid-transition (same trick as the side panes). The handle
        // FLOATS over the panel's top edge (painted after, so it wins hit
        // testing) instead of stacking above it — stacked, its 5px read as
        // dead air between the seam and the tab bar (user report).
        let inner = div()
            .h(px(height))
            .w_full()
            .relative()
            .flex()
            .flex_col()
            .child(div().flex_1().min_h_0().child(panel))
            .child(handle.absolute().top_0().left_0().right_0());

        div()
            .debug_selector(|| "bottom-terminal-dock".into())
            .w_full()
            .flex_none()
            .overflow_hidden()
            .border_t_1()
            .border_color(border)
            .h(px(self.eval_tween(tween, target)))
            .child(inner)
            .into_any_element()
    }

    /// Status strip above the composer: shows the "Sending…" bridge while a
    /// send is in flight, and otherwise reserves its height so the composer
    /// never shifts.
    fn render_status_strip(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::of(cx).clone();
        let now = Utc::now();
        let state = self.state.read(cx);

        // Aligned with the composer column: centered, same max width, small
        // inner gutter (holt's `mx-auto h-6 max-w-3xl px-2`).
        let strip = div()
            .debug_selector(|| "status-strip".into())
            .h(px(Theme::STATUS_STRIP_HEIGHT))
            .flex_none()
            .w_full()
            .max_w(px(768.0))
            .mx_auto()
            .flex()
            .items_center()
            .gap(px(Theme::SPACE_SM))
            .px(px(Theme::SPACE_LG + 8.0))
            .text_size(crate::typography::ui_rems(11.0));

        let Some(chat_id) = state.selected_chat.clone() else {
            return strip.into_any_element();
        };
        let indicator = state.indicator_for(&chat_id, now);
        let sending = self.composer.read(cx).is_sending();

        match indicator {
            // Working, awaiting-input, and errored states live in the
            // transcript and sidebar status — the strip stays empty (its
            // reserved height still steadies the composer).
            Indicator::Working | Indicator::AwaitingInput | Indicator::Errored => {
                strip.into_any_element()
            }
            Indicator::None if sending => strip
                .child(loaders::gradient_spinner(
                    "sending-indicator",
                    &theme,
                    2.5,
                    cx.entity_id(),
                    cx,
                ))
                .child(
                    div()
                        .debug_selector(|| "status-strip-sending".into())
                        .text_size(crate::typography::ui_rems(12.0))
                        .text_color(theme.text_muted)
                        .child(t!("shell_chrome.status_strip.sending")),
                )
                .into_any_element(),
            Indicator::None => strip.into_any_element(),
        }
    }

    fn render_gate_card(&mut self, error: &str, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::of(cx).clone();
        // Backend unreachable: quiet centered copy (holt Gate `Failed`),
        // plus a Retry affordance (the native engine doesn't self-redial).
        let content = div()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(Theme::SPACE_MD))
            .child(
                div()
                    .text_size(crate::typography::ui_rems(14.0))
                    .text_color(theme.text_muted)
                    .child(SharedString::from(error.to_string())),
            )
            .child(
                div()
                    .id("retry-engine")
                    .px(px(12.0))
                    .py(px(6.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(theme.border)
                    .text_size(crate::typography::ui_rems(13.0))
                    .text_color(theme.text)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.glass_hover()))
                    .on_click(cx.listener(|this, _, _, cx| this.retry_engine(cx)))
                    .child(t!("shell_chrome.gate.retry")),
            );
        div()
            .size_full()
            .relative()
            .bg(theme.bg)
            .child(grid_backdrop(&theme))
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    // Keyed (holt App.tsx `<div key={phase}
                    // className="animate-in">`): every gate swap replays the
                    // 0.5s entrance instead of mutating one animated element.
                    .child(motion::fade_in("gate-card-failed", div().child(content))),
            )
            .into_any_element()
    }
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // An MCP authorization stream and its secret input belong to this visit.
        if self.settings_section != Some(SettingsSection::Mcp) {
            self.mcp_page = None;
            self.mcp_sub = None;
        }
        self.viewport_width = f32::from(window.viewport_size().width);
        // The window manager reads the title (Linux titlebars, taskbars); the
        // app's own chrome hides it on macOS. Only a change crosses the FFI.
        let title: SharedString = if self.settings_open() {
            format!("{} — holt", t!("sidebar_spaces.sidebar.settings")).into()
        } else {
            match self.route {
                Route::Chat => {
                    let (title, folder, _, on_canvas) = self.session_title_bits(cx);
                    if on_canvas {
                        format!("{} — holt", t!("shell_chrome.session.default_title")).into()
                    } else {
                        format!("{title} — {}", folder.unwrap_or_else(|| "holt".into())).into()
                    }
                }
                Route::Usage => {
                    format!("{} — holt", t!("shell_chrome.settings_section.usage")).into()
                }
                Route::Scheduled => {
                    format!("{} — holt", t!("shell_chrome.nav_menu.scheduled")).into()
                }
                Route::ChatManager => {
                    format!("{} — holt", t!("shell_chrome.nav_menu.chat_manager")).into()
                }
            }
        };
        if self.window_title.as_deref() != Some(title.as_ref()) {
            window.set_window_title(&title);
            self.window_title = Some(title.to_string());
        }
        // Appearance actions persist independently of the shell. Mirror the
        // globals before any later debounced settings save can overwrite them.
        self.settings.appearance = crate::appearance::mode(cx);
        self.settings.theme_selection = crate::appearance::themes(cx);
        self.settings.accent = crate::appearance::accent(cx);
        self.settings.surface = crate::appearance::surface(cx);
        let theme = Theme::of(cx);
        // The theme frost stays the window-wide backdrop (it shows through
        // the frame's rounded corners); the navigation frame and border draw
        // their own tones on top of it.
        let (frost, text, font) = (theme.glass(), theme.text, theme.font_sans.clone());
        let gate = self
            .debug_gate
            .clone()
            .unwrap_or_else(|| self.state.read(cx).gate());

        // Fullscreen hides the macOS traffic lights — reflow the control
        // cluster with a 200ms ease-out tween. A fullscreen transition
        // resizes the window, which re-renders us, so polling here is exact.
        let fullscreen = window.is_fullscreen();
        if self.fullscreen != Some(fullscreen) {
            if self.fullscreen.is_some() && cfg!(target_os = "macos") {
                self.titlebar_tween = Some(WidthTween::new(
                    titlebar_cluster_start(!fullscreen),
                    titlebar_cluster_start(fullscreen),
                ));
            }
            self.fullscreen = Some(fullscreen);
        }
        // Linux CSD: (re-)resolve which caption buttons we draw and on which
        // side — decorations can flip server↔client at runtime and the
        // desktop's button layout is user configuration.
        self.linux_captions = Self::resolve_linux_captions(window, cx);
        if cfg!(target_os = "linux") && self.button_layout_sub.is_none() {
            self.button_layout_sub =
                Some(cx.observe_button_layout_changed(window, |_, _, cx| cx.notify()));
        }
        // Manual tween drive bookkeeping for this pass (see [`WidthTween`]).
        self.reduced_motion = motion::reduced_motion(cx);
        self.motion_active.set(false);

        if self.activation_sub.is_none() {
            self.activation_sub = Some(cx.observe_window_activation(
                window,
                |this: &mut Shell, window, cx| {
                    if !window.is_window_active() {
                        this.set_jump_hints(false, cx);
                    } else {
                        // Back from a terminal: the branch may have moved.
                        let pickers = this.composer.read(cx).pickers().clone();
                        pickers.update(cx, |pickers, cx| pickers.refresh_refs(cx));
                    }
                },
            ));
        }
        // The quit lifecycle needs the shell's file-draft census (ADR-file-editing-state-belongs-to-spaces);
        // it is a global created before any window, so attach on first
        // render.
        if !self.lifecycle_attached {
            self.lifecycle_attached = true;
            crate::terminal::lifecycle::attach_shell(cx.entity(), cx);
        }

        // Keyboard shortcuts (mod-s/b/j) dispatch through the window focus
        // chain — with nothing focused they go dead. Land initial focus on the
        // composer, and whenever focus is lost with no successor (e.g. the
        // focused element unmounted), route it back there.
        if self.focus_sub.is_none() {
            self.focus_sub = Some(cx.on_focus_lost(window, |this: &mut Shell, window, cx| {
                if this.settings_open() {
                    window.focus(&this.settings_dialog_focus, cx);
                    return;
                }
                match this.route {
                    Route::Chat => window.focus(&this.composer.focus_handle(cx), cx),
                    // No composer here — clear the stale handle so `focused()`
                    // reads None (the render hook below re-lands focus when the
                    // route returns to Chat; a lingering unmounted handle would
                    // otherwise dead-end keyboard dispatch for good).
                    Route::Usage | Route::ChatManager | Route::Scheduled => window.blur(cx),
                }
            }));
        }
        if matches!(gate, GatePhase::Ready)
            && matches!(self.route, Route::Chat)
            && !self.settings_open()
            && window.focused(cx).is_none()
        {
            window.focus(&self.composer.focus_handle(cx), cx);
        }

        let root = div()
            .id("shell-root")
            .relative()
            .flex()
            .flex_row()
            .size_full()
            .bg(frost)
            .text_color(text)
            .font_family(font)
            .text_size(crate::typography::ui_rems(14.0))
            // GPUI Kit's window text selection listens from this zero-size
            // layer. First child, so it is ahead of every participant that
            // reports its geometry: `SelectableText` runs (the Context Usage
            // report) and the scroll-container surfaces
            // (`markdown::selection::SelectionSurface`: the transcript, the
            // diffs, the previews).
            .child(gpui::base::TextSelectionLayer)
            .on_drag_move(cx.listener(Self::on_sidebar_drag))
            .on_drag_move(cx.listener(Self::on_right_pane_drag))
            .on_drag_move(cx.listener(Self::on_file_tree_drag))
            .on_drag_move(cx.listener(Self::on_terminal_drag))
            // The panel shortcuts are chat-scoped chrome: in Settings they are
            // no-ops (holt __root.tsx gates the hotkey on `!isSettings`, and
            // the terminal panel is only mounted on session routes). The
            // sidebar toggle stays live everywhere, as in the original.
            .on_action(cx.listener(|this, _: &ToggleTerminal, window, cx| {
                if matches!(this.route, Route::Chat) && !this.settings_open() {
                    this.toggle_terminal(window, cx)
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| this.toggle_sidebar(cx)))
            // Cmd+S saves the ACTIVE file tab wherever focus sits (the
            // editor, the tree, or the composer) — a no-op otherwise or behind Settings.
            .on_action(cx.listener(|this, _: &crate::files::SaveFile, _, cx| {
                if !this.settings_open() {
                    this.save_active_file(cx);
                }
            }))
            // Cmd+F opens the active file tab's in-file search.
            .on_action(
                cx.listener(|this, _: &crate::files::FindInFile, window, cx| {
                    if this.settings_open() {
                        return;
                    }
                    if let RightSurface::File(id) = this.resolved_right_active(cx)
                        && let Some(space) = this.file_space_key(cx)
                        && let Some(tab) =
                            this.file_state.space(&space).and_then(|tabs| tabs.find(id))
                    {
                        let viewer = tab.viewer.clone();
                        viewer.update(cx, |viewer, cx| {
                            viewer.toggle_search(window, cx);
                        });
                    }
                }),
            )
            // Cmd+Shift+P toggles the active Markdown tab's source/preview
            // mode (ticket 08) — a no-op for every other file tab or behind Settings.
            .on_action(cx.listener(|this, _: &crate::files::TogglePreview, _, cx| {
                if this.settings_open() {
                    return;
                }
                if let RightSurface::File(id) = this.resolved_right_active(cx)
                    && let Some(space) = this.file_space_key(cx)
                    && let Some(tab) = this.file_state.space(&space).and_then(|tabs| tabs.find(id))
                {
                    let viewer = tab.viewer.clone();
                    viewer.update(cx, |viewer, cx| {
                        viewer.toggle_preview(cx);
                    });
                }
            }))
            // New session works from anywhere — the project palette takes over
            // the route. While the palette is open the same chord picks its
            // "No project" row (the row advertises it).
            .on_action(cx.listener(|this, _: &NewSession, _, cx| {
                if this.settings_open() {
                    return;
                }
                if this.pick_new_chat_no_project(cx) {
                    return;
                }
                this.open_new_session(cx)
            }))
            // Native Settings menu item and the platform convention (Cmd+, on
            // macOS, Ctrl+, elsewhere) always land on the default section.
            .on_action(cx.listener(|this, _: &OpenSettings, _, cx| {
                this.open_settings(SettingsSection::General, cx)
            }))
            .on_action(cx.listener(|this, open: &OpenContextUsageSection, _, cx| {
                if matches!(this.route, Route::Chat) && !this.settings_open() {
                    this.open_context_usage(cx);
                    if let Some(panel) = this.context_usage.as_ref() {
                        let section = open.0.clone();
                        panel.update(cx, |panel, cx| panel.reveal_section(&section, cx));
                    }
                    let pickers = this.composer.read(cx).pickers().clone();
                    pickers.update(cx, |pickers, cx| pickers.close(cx));
                }
            }))
            // The Windows menu bar's Exit is the caption button's twin: it
            // asks the lifecycle gate first (unsaved drafts, running
            // terminals) and quits only once that approves. Calling
            // `cx.quit()` directly would skip the gate.
            .on_action(cx.listener(|_, _: &QuitApp, window, cx| {
                crate::terminal::lifecycle::request_close(window, cx, true);
            }))
            // The native About menu item opens the in-app dialog (theme
            // styling + the app logo) rather than a platform alert.
            .on_action(cx.listener(|this, _: &crate::app_menus::About, _, cx| {
                this.about_dialog = true;
                cx.notify();
            }))
            // Chat-scoped, unlike new-session — `cycle_session` holds the guard
            // and says why.
            .on_action(cx.listener(|this, _: &NextSession, _, cx| this.cycle_session(true, cx)))
            .on_action(cx.listener(|this, _: &PrevSession, _, cx| this.cycle_session(false, cx)))
            .on_action(cx.listener(|this, _: &ToggleChanges, _, cx| {
                if matches!(this.route, Route::Chat) && !this.settings_open() {
                    this.toggle_right_pane(cx)
                }
            }))
            // Chat-scoped like the panel toggles: Settings has no current
            // session to archive. Quiet under an open popover, like the other
            // session-nav shortcuts.
            .on_action(cx.listener(|this, _: &ArchiveSession, _, cx| {
                if matches!(this.route, Route::Chat) && !this.overlay_owns_keyboard(cx) {
                    this.archive_selected_chat(cx)
                }
            }))
            // A jump routes back to chat itself, so Settings is not a dead
            // spot — the same call a click on that sidebar row makes. But an
            // open picker/palette owns the keyboard: no jumping underneath
            // it. The MODEL menu advertises these same slots on its rows and
            // this matched binding beats its key handler to the dispatch —
            // forward the slot instead of eating it.
            .on_action(cx.listener(|this, jump: &JumpSession, _, cx| {
                if this.new_chat_picker.is_some() {
                    this.pick_new_chat_project_slot(jump.0, cx);
                    return;
                }
                let pickers = this.composer.read(cx).pickers().clone();
                let handled = pickers.update(cx, |pickers, cx| pickers.jump_model_slot(jump.0, cx));
                if !handled && !this.overlay_owns_keyboard(cx) {
                    this.jump_to_session(jump.0, cx)
                }
            }))
            .on_modifiers_changed(
                cx.listener(|this, event, _, cx| this.on_modifiers_changed(event, cx)),
            )
            .on_action(cx.listener(|this, _: &AddSpacePalette, _, cx| {
                if this.add_space.is_some() {
                    this.add_space = None;
                    cx.notify();
                } else if !this.settings_open() {
                    this.open_add_space(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &OpenFileLookup, _, cx| {
                if this.file_lookup.is_some() || !this.settings_open() {
                    this.toggle_file_lookup(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &OpenChatManager, _, cx| {
                this.open_chat_manager(cx);
            }))
            .on_action(cx.listener(|this, _: &OpenScheduled, _, cx| {
                this.open_scheduled(cx);
            }));

        let root = match &gate {
            // The auth gates are unreachable on the local-only runtime; treat
            // them as Ready rather than dead-ending the shell.
            GatePhase::Ready => {
                // Focus is a sync signal: on the rising edge of window
                // activation, nudge every open room to verify liveness — a
                // broadcast-deaf socket (accepted writes, runtime pongs,
                // nothing delivered; 2026-08-04 incident) then heals within
                // seconds of the user looking at the app rather than waiting
                // out the background probe cadence.
                let window_active = window.is_window_active();
                if window_active && !self.was_window_active {
                    self.state.update(cx, |s, cx| s.probe_sync(cx));
                }
                self.was_window_active = window_active;
                // A run finishing while you're LOOKING at the session must not
                // badge "completed" until you leave and return — mark it seen
                // live while the window is active (idempotent guard inside;
                // one extra frame settles it).
                if window_active {
                    let unseen_selected = {
                        let s = self.state.read(cx);
                        s.selected_chat_row()
                            .filter(|c| c.unseen())
                            .map(|c| c.id.clone())
                    };
                    if let Some(chat_id) = unseen_selected {
                        self.state
                            .update(cx, |s, cx| s.mark_chat_seen(&chat_id, cx));
                    }
                }
                // Capture knob: `HOLT_OPEN_DIALOG=model` pops the combined
                // provider/model menu (needs `window`, so it fires here rather
                // than in `on_state_changed`).
                if self.debug_dialog.as_deref() == Some("model") {
                    self.debug_dialog = None;
                    self.composer
                        .update(cx, |c, cx| c.open_model_menu(window, cx));
                }
                // MessageRail width gate: hide below 48rem of main-panel width.
                let viewport = f32::from(window.viewport_size().width);
                // Stamped for `right_target` — the expanded changes panel
                // sizes itself to the viewport.
                self.viewport_width = viewport;
                // Chat Controls: while the panel shows, the conversation
                // content gives up its width (see `chat_controls_inset_now`).
                self.chat_controls_inset = self.chat_controls_inset_now(cx);
                let main_target_width =
                    conversation_width(viewport, self.sidebar_target(), self.right_target(cx));
                let main_transition = self.active_tween_endpoints(self.main_takeover_tween);
                let main_content_width =
                    stable_panel_content_width(main_target_width, main_transition);
                let main_width = (main_content_width - self.chat_controls_inset - 10.0).max(0.0);
                self.composer.update(cx, |composer, cx| {
                    composer.set_available_width(main_width, cx)
                });
                let stack_h = self.bottom_stack.get();
                self.transcript.update(cx, |t, cx| {
                    t.set_rail_enabled(rail::rail_visible(main_width), cx);
                    t.set_bottom_clearance(stack_h, cx);
                });

                let sidebar = self.render_sidebar(cx);
                let sidebar_handle = self.resize_handle(
                    "sidebar-resize",
                    || SidebarResize,
                    |shell, _| shell.settings.sidebar_width = SIDEBAR_DEFAULT,
                    cx,
                );
                let main = self.render_main(cx);
                // The Changes pane is chat-scoped chrome. Settings is a
                // dialog over the current route, so an open pane stays
                // mounted behind the scrim with the conversation.
                let on_chat = matches!(self.route, Route::Chat);
                let right_open = on_chat && self.right_pane_open(cx);
                // Takeover mode derives its width from the viewport, so a
                // manual drag handle would fight the expanded target.
                let right_handle = (right_open
                    && !self.right_pane_expanded
                    && !self.tween_active(self.right_tween))
                .then(|| {
                    self.resize_handle(
                        "right-pane-resize",
                        || RightPaneResize,
                        |shell, _| shell.settings.right_pane_width = RIGHT_PANE_DEFAULT,
                        cx,
                    )
                    // A forgiving transparent hit target centered on the
                    // seam; the panel's 1px border remains the visual divider.
                    .left(px(-6.0))
                });
                let right: AnyElement = if on_chat {
                    self.render_right_pane(cx)
                } else {
                    Empty.into_any_element()
                };
                let overlays = self.render_overlays(window.viewport_size(), window, cx);
                // No inset cards (user request): the conversation column sits
                // flush and unbordered, the transcript directly on the frost
                // glass; the changes pane is a flush left-bordered glass panel
                // (built inside `render_right_pane`).
                let main = if main_transition.is_some() {
                    div()
                        .h_full()
                        .w(px(main_content_width))
                        .flex_none()
                        .flex()
                        .child(main)
                        .into_any_element()
                } else {
                    main
                };
                let card: AnyElement = div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .overflow_hidden()
                    .child(main)
                    .into_any_element();
                // The whole app page is one keyed `animate-in` entrance (holt
                // App.tsx `<div key={phase} className="animate-in h-full">`):
                // Fade the page in when arriving from a connection gate.
                // The sidebar resize handle FLOATS over the sidebar/card seam
                // (zero layout width, same idiom as the changes-pane grabber)
                // so the sidebar's right gutter stays exactly as wide as its
                // left one — a 5px flex child here read as lopsided spacing.
                let sidebar_seam = div()
                    .w(px(0.0))
                    .h_full()
                    .flex_none()
                    .relative()
                    .child(sidebar_handle.left(px(-6.0)));
                // Keep the right resize target outside the pane's
                // overflow-hidden width container. This mirrors the sidebar
                // seam and lets the target straddle both adjacent panes.
                let right_seam: AnyElement = if let Some(handle) = right_handle {
                    div()
                        .w(px(0.0))
                        .h_full()
                        .flex_none()
                        .relative()
                        .child(handle)
                        .into_any_element()
                } else {
                    Empty.into_any_element()
                };
                // Windows runs a dedicated titlebar strip in normal flow
                // (Kimi-desktop layout) instead of the overlay titlebar +
                // control cluster; `None` on macOS/Linux.
                let windows_strip = self.render_windows_strip(cx);
                let title_bar = self.render_title_bar(cx);
                let mut title_bar = Some(title_bar);
                // Sidebar tone: a slightly lighter column behind the sidebar,
                // spanning the FULL window height (under the traffic lights,
                // through the titlebar, down to the bottom edge). Its width
                // rides the same tween as the sidebar, so the tone melts away
                // with the collapse instead of vanishing in a frame.
                let sidebar_now = self.eval_tween(self.sidebar_tween, self.sidebar_target());
                // The chat sidebar uses the shared frame without another pair
                // of edge lines; collapsed content leaves no separator behind.
                let sidebar_tone = div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left_0()
                    .w(px(sidebar_now))
                    .bg(crate::theme::wash(0.05));
                // The content row spans the FULL window height on
                // macOS/Linux — the titlebar overlays it (glass, no fill), so
                // the transcript can scroll under the header. Columns that must NOT
                // underlap (sidebar content, the changes panel, settings) pad themselves
                // down by the titlebar height. On Windows the strip takes its own band
                // and this row starts below it (`chrome_top_inset` is 0).
                let content_row = div()
                    .size_full()
                    .flex()
                    .flex_row()
                    .child(sidebar)
                    .child(sidebar_seam)
                    .child(
                        div()
                            .debug_selector(|| "workspace-content".into())
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .flex()
                            .flex_col()
                            // Windows: the session/settings header is a normal
                            // flow row at the column's top; the overlay layer
                            // below never mounts there.
                            .when_some(
                                if windows_strip.is_some() {
                                    title_bar.take()
                                } else {
                                    None
                                },
                                |el, bar| el.child(bar),
                            )
                            .child(
                                div()
                                    .debug_selector(|| "workspace-top".into())
                                    .flex_1()
                                    .min_h_0()
                                    .flex()
                                    .child(card)
                                    .child(right_seam)
                                    .child(right),
                            )
                            .when(on_chat, |el| el.child(self.render_terminal_container(cx))),
                    );
                let page = div().size_full().relative().child(sidebar_tone);
                let page =
                    if let Some(strip) = windows_strip {
                        page.flex()
                            .flex_col()
                            .child(strip)
                            .child(div().flex_1().min_h_0().relative().child(content_row))
                    } else {
                        page.child(content_row)
                            .child(div().absolute().top_0().left_0().right_0().child(
                                title_bar.take().unwrap_or_else(|| div().into_any_element()),
                            ))
                            .child(self.render_titlebar_cluster(cx))
                            .child(self.render_sidebar_view_overlay(cx))
                    };
                let page = page
                    .children(self.render_windows_caption_controls(window, cx))
                    .children(self.render_linux_caption_controls(window, cx));
                let app = div()
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .overflow_hidden()
                    .rounded(px(APP_RADIUS))
                    // Keep the entrance on the full-size page: fade_in makes
                    // its element relative, cancelling absolute inset sizing.
                    .child(motion::fade_in("phase-app", page));
                let frame = div()
                    .debug_selector(|| "desktop-frame".into())
                    .absolute()
                    .top(px(SHELL_INSET))
                    .right(px(SHELL_INSET))
                    .bottom(px(SHELL_INSET))
                    .left(px(SHELL_INSET))
                    .flex()
                    .flex_row()
                    .child(app);
                root.child(frame).children(overlays)
            }
            GatePhase::Loading => root.bg(frost),
            GatePhase::Failed(error) => {
                let card = self.render_gate_card(error, cx);
                root.bg(frost).child(card)
            }
        };

        // A manually-driven tween is mid-flight: keep frames coming (the same
        // scheduling `with_animation` would have requested). Hover color fades
        // ride the same clock; their once-per-frame tick lives here (this is
        // the window's root render — it runs exactly once per frame).
        if self.motion_active.get() | motion::hover_fades_active() {
            window.request_animation_frame();
        }

        // Ready-page caption controls live inside the rounded app frame above;
        // gate pages keep them at the window edge. Gate pages also need a drag
        // surface because they do not render the unified tabs/settings titlebar
        // — on Windows the native `Drag` control area, on Linux the explicit
        // `start_window_move` strip (the control-area hit-test is inert
        // there); macOS drags gate windows natively.
        let root = if matches!(gate, GatePhase::Ready) || cfg!(target_os = "macos") {
            root
        } else {
            root.child(
                self.titlebar_drag_region(
                    "gate-titlebar-drag",
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .right_0()
                        .h(px(Theme::TITLEBAR_HEIGHT)),
                    cx,
                ),
            )
        };
        if matches!(gate, GatePhase::Ready) {
            root
        } else {
            root.children(self.render_windows_caption_controls(window, cx))
                .children(self.render_linux_caption_controls(window, cx))
        }
    }
}

/// Anchor a right-aligned deferred overlay below the window chrome band.
fn top_right_overlay(
    id: &'static str,
    viewport: gpui::Size<Pixels>,
    top_inset: f32,
    right_inset: f32,
    priority: usize,
    content: gpui::Div,
) -> AnyElement {
    gpui::deferred(
        gpui::anchored()
            .position(gpui::point(px(0.0), px(0.0)))
            .child(
                content
                    .id(id)
                    .w(viewport.width)
                    .flex()
                    .flex_col()
                    .items_end()
                    .pt(px(top_inset))
                    .pr(px(right_inset)),
            ),
    )
    .priority(priority)
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The merge-ownership invariant: a Shell layout save must merge only the
    /// fields the Shell owns, so a stale working copy cannot roll back
    /// another writer's choices (notification toggles, disabled skills).
    #[gpui::test]
    fn schedule_save_merges_only_shell_owned_fields(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        cx.update(|cx| {
            cx.set_global(Theme::default());
            let mut seeded = UiSettings::default();
            seeded.completion_notifications = false;
            seeded.disabled_skills = vec!["grill".into()];
            crate::settings::init(seeded, dir.path(), cx);
        });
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
        shell.update(cx, |shell, cx| {
            shell.settings.sidebar_width = 300.0;
            shell.settings.sidebar_organization = SidebarOrganization::ByTimeline;
            shell.settings.file_navigation.insert(
                "space-a".into(),
                settings::SpaceFileNavigation {
                    tabs: vec![settings::PersistedFileTab {
                        path: "/tmp/space-a/src/main.rs".into(),
                        pinned: true,
                    }],
                    selected: Some(0),
                    expanded: vec!["/tmp/space-a/src".into()],
                },
            );
            shell.schedule_save(cx);
        });
        cx.update(|cx| {
            let current = crate::settings::current(cx);
            assert_eq!(current.sidebar_width, 300.0);
            assert_eq!(
                current.sidebar_organization,
                SidebarOrganization::ByTimeline
            );
            assert!(!current.completion_notifications);
            assert_eq!(current.disabled_skills, ["grill".to_string()]);
            assert!(current.file_navigation.contains_key("space-a"));
            crate::settings::flush(cx);
        });
        let reloaded = UiSettings::load(dir.path());
        assert_eq!(reloaded.sidebar_width, 300.0);
        assert_eq!(
            reloaded.sidebar_organization,
            SidebarOrganization::ByTimeline
        );
        assert!(!reloaded.completion_notifications);
        assert_eq!(reloaded.disabled_skills, ["grill".to_string()]);
        let navigation = &reloaded.file_navigation["space-a"];
        assert_eq!(navigation.tabs.len(), 1);
        assert_eq!(navigation.selected, Some(0));
        assert_eq!(navigation.expanded, ["/tmp/space-a/src".to_string()]);
    }

    #[gpui::test]
    fn window_resize_persists_the_size_for_the_next_launch(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        cx.update(|cx| {
            cx.set_global(Theme::default());
            crate::settings::init(UiSettings::default(), dir.path(), cx);
        });
        let state = cx.new(|_| AppState::new());
        let (_shell, cx) = cx.add_window_view(|window, cx| {
            let mut shell = Shell::new(
                state,
                EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            );
            shell.observe_window_geometry(window, cx);
            shell
        });

        cx.simulate_resize(gpui::size(px(1101.0), px(733.0)));
        cx.run_until_parked();
        cx.update(|_, cx| {
            let current = crate::settings::current(cx);
            assert_eq!(current.window_width, 1101.0);
            assert_eq!(current.window_height, 733.0);
            crate::settings::flush(cx);
        });
        let reloaded = UiSettings::load(dir.path());
        assert_eq!(reloaded.window_width, 1101.0);
        assert_eq!(reloaded.window_height, 733.0);
    }

    #[gpui::test]
    fn terminal_hosts_coexist_below_and_beside_the_chat(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| cx.set_global(Theme::default()));
        let state = cx.new(|_| {
            let mut state = AppState::new();
            state.selected_chat = Some("terminal-layout".into());
            state.chats.push(
                serde_json::from_value(serde_json::json!({
                    "id": "terminal-layout", "deviceId": "test-device", "archived": false,
                    "cwd": "/tmp", "createdAt": "2026-09-07T00:00:00Z"
                }))
                .unwrap(),
            );
            state
        });
        let (shell, cx) = cx.add_window_view(|_, cx| {
            let mut shell = Shell::new(
                state,
                EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            );
            shell.debug_gate = Some(GatePhase::Ready);
            shell.route = Route::Chat;
            shell.active_chat = "terminal-layout".into();
            shell
        });
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                shell.toggle_terminal(window, cx);
                shell.toggle_right_pane(cx);
                let bottom = shell.terminal_panel(cx);
                let right = shell.right_terminal_panel(cx);
                assert_ne!(bottom.entity_id(), right.entity_id());
                shell.set_right_active(RightSurface::Terminal(1), cx);
                assert!(shell.terminal_open(cx));
                assert!(shell.right_pane_open(cx));
                shell.toggle_terminal(window, cx);
                assert!(!shell.terminal_open(cx));
                assert!(shell.right_pane_open(cx));
                shell.toggle_terminal(window, cx);
                assert!(shell.terminal_open(cx));
                assert!(shell.right_pane_open(cx));
                assert_eq!(bottom.entity_id(), shell.terminal_panel(cx).entity_id());
                assert_eq!(
                    right.entity_id(),
                    shell.right_terminal_panel(cx).entity_id()
                );
                shell.terminal_tween = None;
                shell.right_tween = None;
            });
        });
        for size in [
            gpui::size(px(1280.0), px(900.0)),
            gpui::size(px(960.0), px(700.0)),
        ] {
            cx.simulate_resize(size);
            cx.run_until_parked();
            let workspace = cx.debug_bounds("workspace-content").unwrap();
            let top = cx.debug_bounds("workspace-top").unwrap();
            let dock = cx.debug_bounds("bottom-terminal-dock").unwrap();
            let frame = cx.debug_bounds("desktop-frame").unwrap();
            assert_eq!(frame.left(), px(0.0));
            assert_eq!(frame.right(), size.width);
            assert_eq!(frame.top(), px(0.0));
            assert_eq!(frame.bottom(), size.height);
            assert_eq!(dock.left(), workspace.left());
            assert_eq!(dock.right(), workspace.right());
            assert_eq!(dock.top(), top.bottom());
            assert_eq!(dock.bottom(), workspace.bottom());
            assert!(top.size.height > px(0.0));
            assert!(dock.size.height >= px(160.0));
        }
    }

    /// The usage popover must survive its frame vanishing underneath it: a
    /// chat switch clears `chat_usage` while the popover is still mounted
    /// (its exit animation keeps it so for ~140ms), and the composer's
    /// re-render reads that same state. This is the full-Shell regression
    /// for the `.expect` panic the review found — mount the shell, open the
    /// popover, switch chats, and let the re-render run.
    #[gpui::test]
    fn the_usage_popover_survives_a_chat_switch(cx: &mut gpui::TestAppContext) {
        let _locale = crate::i18n::tests::locale_lock();
        cx.update(|cx| cx.set_global(Theme::default()));
        let state = cx.new(|_| {
            let mut state = AppState::new();
            for id in ["usage-chat", "other-chat"] {
                state.chats.push(
                    serde_json::from_value(serde_json::json!({
                        "id": id, "deviceId": "test-device", "archived": false,
                        "cwd": "/tmp", "createdAt": "2026-11-01T00:00:00Z"
                    }))
                    .unwrap(),
                );
            }
            state.selected_chat = Some("usage-chat".into());
            // An existing usage frame: the ring renders and the popover has
            // something to mount.
            state.chat_usage = Some(
                serde_json::from_value(serde_json::json!({
                    "gross": 780,
                    "byKind": {"turn": {"input": 700, "output": 70, "cacheRead": 7, "cacheWrite": 3}},
                    "recordCount": 1,
                    "occupancy": {"tokens": 710, "contextWindow": 1000000, "estimated": false}
                }))
                .unwrap(),
            );
            state
        });
        let (shell, cx) = cx.add_window_view(|_, cx| {
            let mut shell = Shell::new(
                state.clone(),
                EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            );
            shell.debug_gate = Some(GatePhase::Ready);
            shell.route = Route::Chat;
            shell.active_chat = "usage-chat".into();
            shell
        });
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("chat-usage-ring").is_some(),
            "the composer renders the ring for a chat with a frame"
        );

        // Open the popover exactly as the ring's click does.
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                let pickers = shell.composer.read(cx).pickers().clone();
                pickers.update(cx, |pickers, cx| pickers.toggle_context_usage(window, cx));
            });
        });
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("chat-usage-card").is_some(),
            "the popover mounts the usage card"
        );

        // The frame vanishes the way a chat switch makes it. The picker
        // observes the same loss: it closes (nothing left to show, and an
        // open picker would keep swallowing shortcuts over the new chat),
        // and the composer's re-render unmounts the overlay without
        // expecting a frame.
        state.update(cx, |state, cx| {
            state.select_chat(Some("other-chat".into()), cx)
        });
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("chat-usage-card").is_none(),
            "the overlay unmounts with its frame"
        );
        // Let the exit animation finish before the new chat's first frame
        // lands: a frame arriving inside the ~100ms exit paints within the
        // dying overlay, and that transient is the old popover leaving —
        // not a reopen. The closing phase times its own `Instant` off the
        // wall while the reap timer rides the test executor's fake clock,
        // so both have to move past the exit span.
        std::thread::sleep(std::time::Duration::from_millis(130));
        cx.background_executor
            .advance_clock(std::time::Duration::from_millis(130));
        cx.run_until_parked();
        assert!(
            !cx.read(|cx| {
                shell
                    .read(cx)
                    .composer
                    .read(cx)
                    .pickers()
                    .read(cx)
                    .context_usage_open()
            }),
            "the picker itself closes, not just the overlay"
        );

        // The new chat's next frame does NOT resurrect the popover: it
        // stays closed until the user's own ring click on the new chat.
        state.update(cx, |state, cx| {
            state.chat_usage = Some(
                serde_json::from_value(serde_json::json!({
                    "gross": 1,
                    "byKind": {},
                    "recordCount": 1,
                    "occupancy": {"tokens": 1, "contextWindow": 1000000, "estimated": true}
                }))
                .unwrap(),
            );
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("chat-usage-card").is_none());

        // A fresh open on the new chat's frame re-mounts it.
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                let pickers = shell.composer.read(cx).pickers().clone();
                pickers.update(cx, |pickers, cx| pickers.toggle_context_usage(window, cx));
            });
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("chat-usage-card").is_some());
    }

    /// The Turn review companion (ADR-turn-change-sets-and-review ticket 04): a card's file row
    /// opens ONE read-only surface in the right pane and aims it at the Turn's
    /// file; a second selection re-aims that same surface rather than
    /// stacking tabs; a closed review is recreated by the next selection.
    #[gpui::test]
    fn turn_review_opens_reaims_and_recreates(cx: &mut gpui::TestAppContext) {
        // The surface row label is catalog-driven (`terminal_panel.surface.
        // review`): hold the locale lock against the i18n switch tests.
        let _locale = crate::i18n::tests::locale_lock();
        cx.update(|cx| cx.set_global(Theme::default()));
        let state = cx.new(|_| {
            let mut state = AppState::new();
            state.selected_chat = Some("review-chat".into());
            state.chats.push(
                serde_json::from_value(serde_json::json!({
                    "id": "review-chat", "deviceId": "test-device", "archived": false,
                    "cwd": "/tmp", "createdAt": "2026-09-11T00:00:00Z"
                }))
                .unwrap(),
            );
            state.turn_change_sets.insert(
                "m-1".into(),
                holt_proto::TurnChangeSet {
                    chat_id: "review-chat".into(),
                    message_id: "m-1".into(),
                    phase: holt_proto::TurnChangeSetPhase::Final,
                    files: vec![
                        holt_proto::TurnFileChange {
                            path: "a.rs".into(),
                            old_path: None,
                            status: holt_proto::TurnFileChangeStatus::Modified,
                            additions: 1,
                            deletions: 1,
                            binary: false,
                        },
                        holt_proto::TurnFileChange {
                            path: "gone.txt".into(),
                            old_path: None,
                            status: holt_proto::TurnFileChangeStatus::Deleted,
                            additions: 0,
                            deletions: 3,
                            binary: false,
                        },
                    ],
                    additions: 1,
                    deletions: 4,
                    truncated: false,
                    updated_at: chrono::Utc::now(),
                },
            );
            state
        });
        let (shell, cx) = cx.add_window_view(|_, cx| {
            let mut shell = Shell::new(
                state,
                EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            );
            shell.debug_gate = Some(GatePhase::Ready);
            shell.route = Route::Chat;
            shell.active_chat = "review-chat".into();
            shell
        });
        let aimed_path = |shell: &Shell, id: u64, cx: &App| {
            shell
                .turn_reviews
                .get(&id)
                .map(|review| review.read(cx).header_path())
        };
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                // Review with no file named: the pane opens (it may still be
                // closed) on the Turn's first file.
                shell.open_turn_review("review-chat".into(), "m-1".into(), None, cx);
                assert!(shell.right_pane_open(cx));
                let RightSurface::TurnReview(first) = shell.resolved_right_active(cx) else {
                    panic!("the review is the active right surface");
                };
                assert_eq!(
                    aimed_path(shell, first, cx).as_deref(),
                    Some("a.rs"),
                    "an unscoped review aims the Turn's first file"
                );

                // A row's Review re-aims the SAME companion: one surface,
                // never a second tab.
                shell.open_turn_review(
                    "review-chat".into(),
                    "m-1".into(),
                    Some("gone.txt".into()),
                    cx,
                );
                let RightSurface::TurnReview(second) = shell.resolved_right_active(cx) else {
                    panic!("the re-aimed review stays active");
                };
                assert_eq!(second, first, "a new selection reuses the one surface");
                assert_eq!(aimed_path(shell, second, cx).as_deref(), Some("gone.txt"));
                let rows = shell.right_surface_rows(cx);
                assert_eq!(rows.len(), 1, "the review stacks no tabs");
                assert_eq!(
                    rows[0].1.as_ref(),
                    crate::i18n::t!("terminal_panel.surface.review").as_ref()
                );

                // Closing drops the companion; the next selection builds a
                // fresh surface instead of resurrecting the old one.
                shell.close_right_surface(RightSurface::TurnReview(first), window, cx);
                assert!(shell.turn_reviews.is_empty());
                assert_eq!(shell.resolved_right_active(cx), RightSurface::Picker);
                shell.open_turn_review("review-chat".into(), "m-1".into(), None, cx);
                let RightSurface::TurnReview(recreated) = shell.resolved_right_active(cx) else {
                    panic!("the review reopens after a close");
                };
                assert_ne!(recreated, first, "a closed review is recreated, not reused");
                assert_eq!(aimed_path(shell, recreated, cx).as_deref(), Some("a.rs"));
            });
        });
    }

    #[gpui::test]
    fn context_report_opens_reuses_and_closes_its_surface(cx: &mut gpui::TestAppContext) {
        let _locale = crate::i18n::tests::locale_lock();
        cx.update(|cx| cx.set_global(Theme::default()));
        let state = cx.new(|_| {
            let mut state = AppState::new();
            state.selected_chat = Some("context-chat".into());
            // A restored usage frame makes the first Shell render mount the
            // composer ring immediately, exercising the real startup path.
            state.chat_usage = Some(holt_proto::ChatUsage::default());
            state.chats.push(
                serde_json::from_value(serde_json::json!({
                    "id": "context-chat", "deviceId": "test-device", "archived": false,
                    "cwd": "/tmp", "createdAt": "2026-09-11T00:00:00Z"
                }))
                .unwrap(),
            );
            state
        });
        let (shell, cx) = cx.add_window_view(|_, cx| {
            let mut shell = Shell::new(
                state,
                EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            );
            shell.debug_gate = Some(GatePhase::Ready);
            shell.route = Route::Chat;
            shell.active_chat = "context-chat".into();
            shell
        });
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                shell.open_context_usage(cx);
                assert!(shell.right_pane_open(cx));
                assert_eq!(shell.resolved_right_active(cx), RightSurface::ContextUsage);
                assert!(shell.context_usage.is_some());
                assert_eq!(shell.right_surface_rows(cx).len(), 1);

                shell.open_context_usage(cx);
                assert_eq!(
                    shell.right_surface_rows(cx).len(),
                    1,
                    "the report action reuses the chat's tab"
                );

                shell.close_right_surface(RightSurface::ContextUsage, window, cx);
                assert!(shell.context_usage.is_none());
                assert_eq!(shell.resolved_right_active(cx), RightSurface::Picker);
                shell.open_context_usage(cx);
                assert_eq!(shell.right_surface_rows(cx).len(), 1);
                assert_eq!(shell.resolved_right_active(cx), RightSurface::ContextUsage);
            });
        });
    }

    /// Closing the last surface tab closes the pane with it, while a pane the
    /// user opened on purpose stays up on the picker, and a strip that still
    /// holds a tab keeps the pane (user request).
    #[gpui::test]
    fn closing_the_last_surface_tab_closes_the_pane(cx: &mut gpui::TestAppContext) {
        let _locale = crate::i18n::tests::locale_lock();
        cx.update(|cx| cx.set_global(Theme::default()));
        let state = cx.new(|_| {
            let mut state = AppState::new();
            state.selected_chat = Some("context-chat".into());
            state.chats.push(
                serde_json::from_value(serde_json::json!({
                    "id": "context-chat", "deviceId": "test-device", "archived": false,
                    "cwd": "/tmp", "createdAt": "2026-09-11T00:00:00Z"
                }))
                .unwrap(),
            );
            state
        });
        let (shell, cx) = cx.add_window_view(|_, cx| {
            let mut shell = Shell::new(
                state,
                EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            );
            shell.debug_gate = Some(GatePhase::Ready);
            shell.route = Route::Chat;
            shell.active_chat = "context-chat".into();
            shell
        });
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                // Opened on purpose with nothing to show: the picker's pane,
                // and it stays up.
                shell.toggle_right_pane(cx);
                assert!(shell.right_pane_open(cx));
                assert_eq!(shell.resolved_right_active(cx), RightSurface::Picker);

                // Two tabs: the Context Usage report and a fresh diff.
                shell.open_context_usage(cx);
                shell.add_diff_surface(cx);
                let rows = shell.right_surface_rows(cx);
                assert_eq!(rows.len(), 2, "{rows:?}");
                let diff = rows
                    .iter()
                    .find_map(|(surface, _)| {
                        matches!(surface, RightSurface::Diff(_)).then_some(*surface)
                    })
                    .expect("the diff tab is on the strip");

                shell.close_right_surface(diff, window, cx);
                assert!(
                    shell.right_pane_open(cx),
                    "a strip that still holds a tab keeps the pane"
                );
                assert_eq!(shell.right_surface_rows(cx).len(), 1);

                shell.close_right_surface(RightSurface::ContextUsage, window, cx);
                assert!(
                    !shell.right_pane_open(cx),
                    "the last tab's close closes the pane"
                );
                let panels = shell.panels.get(&shell.panel_key(cx));
                assert_eq!(panels.right_active, RightSurface::Picker);

                // The next explicit open lands on the picker again.
                shell.toggle_right_pane(cx);
                assert!(shell.right_pane_open(cx));
                assert_eq!(shell.resolved_right_active(cx), RightSurface::Picker);
            });
        });
    }

    /// A background process's log is a strip tab like any other: closing the
    /// last one closes the pane (user request).
    #[gpui::test]
    fn closing_the_last_process_log_closes_the_pane(cx: &mut gpui::TestAppContext) {
        let _locale = crate::i18n::tests::locale_lock();
        cx.update(|cx| cx.set_global(Theme::default()));
        let state = cx.new(|_| {
            let mut state = AppState::new();
            state.selected_chat = Some("context-chat".into());
            state.chats.push(
                serde_json::from_value(serde_json::json!({
                    "id": "context-chat", "deviceId": "test-device", "archived": false,
                    "cwd": "/tmp", "createdAt": "2026-09-11T00:00:00Z"
                }))
                .unwrap(),
            );
            state
        });
        let (shell, cx) = cx.add_window_view(|_, cx| {
            let mut shell = Shell::new(
                state,
                EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            );
            shell.debug_gate = Some(GatePhase::Ready);
            shell.route = Route::Chat;
            shell.active_chat = "context-chat".into();
            shell
        });
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                let status: holt_rpc::background::BackgroundProcessStatus =
                    serde_json::from_value(serde_json::json!({
                        "processId": "p-1", "chatId": "context-chat", "command": "cargo test",
                        "cwd": "/tmp", "running": true, "startedAt": 0
                    }))
                    .unwrap();
                shell.open_process_log(&status, cx);
                assert!(shell.right_pane_open(cx), "opening a log opens the pane");
                assert_eq!(shell.right_surface_rows(cx).len(), 1);
                let id = shell.process_log_seq;
                assert_eq!(
                    shell.resolved_right_active(cx),
                    RightSurface::ProcessLog(id)
                );

                shell.close_right_surface(RightSurface::ProcessLog(id), window, cx);
                assert!(
                    !shell.right_pane_open(cx),
                    "the last log's close closes the pane"
                );
                assert!(shell.process_logs.is_empty());
            });
        });
    }

    #[gpui::test]
    fn every_default_shortcut_binds_on_this_platform(cx: &mut gpui::TestAppContext) {
        // `apply_keymap` silently falls back on an unparseable combo, so a
        // default gpui cannot parse would ship as a dead shortcut.
        cx.update(|cx| {
            for id in crate::settings::ShortcutId::ALL {
                let combo = platform_combo(id.default_combo());
                assert!(
                    Keystroke::parse_with_os(&combo, cx.platform_info().os).is_ok(),
                    "{} default {combo:?} does not parse",
                    id.label()
                );
            }
        });
    }

    #[test]
    fn pane_resize_hitboxes_yield_the_titlebar_chrome() {
        // The overlay titlebar band on macOS/Linux; Windows runs the strip in
        // normal flow, so the panes there start below it already.
        assert_eq!(PANE_RESIZE_HITBOX_TOP, Theme::chrome_top_inset());
        // Window-anchored overlays clear the WHOLE chrome: one band where the
        // titlebar is an overlay, the strip + its flow header row on Windows.
        let chrome = Theme::window_chrome_height();
        assert_eq!(
            chrome,
            Theme::TITLEBAR_HEIGHT
                * if cfg!(target_os = "windows") {
                    2.0
                } else {
                    1.0
                }
        );
        assert!(chrome >= Theme::chrome_top_inset());
        // What a window-anchored overlay must clear: the two flow rows on
        // Windows, nothing where the titlebar is an overlay.
        assert_eq!(
            Theme::flow_chrome_height(),
            if cfg!(target_os = "windows") {
                Theme::window_chrome_height()
            } else {
                0.0
            }
        );
    }

    #[test]
    fn right_panel_content_keeps_the_larger_width_only_during_transition() {
        assert_eq!(right_panel_content_width(520.0, None, None), 520.0);
        assert_eq!(
            right_panel_content_width(0.0, Some((520.0, 0.0)), None),
            520.0
        );
        assert_eq!(
            right_panel_content_width(760.0, Some((520.0, 760.0)), None),
            760.0
        );
        assert_eq!(
            right_panel_content_width(1064.0, Some((520.0, 1064.0)), Some(760.0)),
            760.0
        );

        let conversation = conversation_width(1320.0, 256.0, 520.0);
        let takeover = conversation_width(1320.0, 256.0, 1064.0);
        assert_eq!(conversation, 544.0);
        assert_eq!(takeover, 0.0);
        assert_eq!(
            stable_panel_content_width(takeover, Some((conversation, takeover))),
            conversation
        );
        assert_eq!(
            stable_panel_content_width(conversation, Some((takeover, conversation))),
            conversation
        );
    }

    /// A state holding one Routine whose only run (Chat "run-chat") has
    /// `outcome`.
    fn routine_state(outcome: &str) -> AppState {
        let mut state = AppState::new();
        state.chats.push(
            serde_json::from_value(serde_json::json!({
                "id": "run-chat", "deviceId": "test-device", "archived": false,
                "cwd": "/tmp", "createdAt": "2026-10-07T09:00:00Z"
            }))
            .unwrap(),
        );
        state.routines.push(
            serde_json::from_value(serde_json::json!({
                "id": "r1", "name": "Daily digest", "spaceId": "space-1",
                "prompt": "Summarize.", "cron": "0 9 * * *", "timeZone": "UTC",
                "config": {
                    "provider": "openai", "model": "openai/gpt-5.4",
                    "reasoning": null, "permissionMode": "auto-review"
                },
                "checkout": "main-checkout", "createdAt": "2026-10-07T08:00:00Z",
                "runs": [{
                    "firedAt": "2026-10-07T09:00:00Z", "outcome": outcome,
                    "chatId": "run-chat"
                }],
            }))
            .unwrap(),
        );
        state
    }

    /// The run caption's click lands on the Routine's edit form.
    #[gpui::test]
    fn open_routine_edits_it(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| cx.set_global(Theme::default()));
        let state = cx.new(|_| routine_state("succeeded"));
        let (shell, cx) = cx.add_window_view(|_, cx| {
            let mut shell = Shell::new(
                state,
                EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            );
            shell.debug_gate = Some(GatePhase::Ready);
            shell
        });
        shell.update(cx, |shell, cx| shell.open_routine("r1".into(), cx));
        cx.run_until_parked();
        let page = shell.update(cx, |shell, cx| {
            assert!(matches!(shell.route, Route::Scheduled));
            assert_eq!(shell.nav.current().clone(), NavEntry::Scheduled);
            shell.scheduled_page(cx)
        });
        assert_eq!(
            page.read_with(cx, |page, cx| page.form_snapshot(cx))
                .and_then(|(id, _, _)| id),
            Some("r1".to_string())
        );
    }

    #[gpui::test]
    fn editing_a_routine_prefills_the_form(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| cx.set_global(Theme::default()));
        let state = cx.new(|_| routine_state("succeeded"));
        let (shell, cx) = cx.add_window_view(|_, cx| {
            let mut shell = Shell::new(
                state,
                EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            );
            shell.debug_gate = Some(GatePhase::Ready);
            shell
        });
        let page = shell.update(cx, |shell, cx| {
            shell.open_scheduled(cx);
            shell.scheduled_page(cx)
        });
        page.update(cx, |page, cx| page.edit_routine("r1", cx));
        cx.run_until_parked();
        assert_eq!(
            page.read_with(cx, |page, cx| page.form_snapshot(cx)),
            Some((
                Some("r1".to_string()),
                "Daily digest".to_string(),
                "0 9 * * *".to_string()
            ))
        );
        assert!(cx.debug_bounds("routine-form-preview").is_some());
    }

    #[gpui::test]
    fn a_live_run_marks_the_nav_menu_and_the_card(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| cx.set_global(Theme::default()));
        let state = cx.new(|_| routine_state("waiting"));
        let (shell, cx) = cx.add_window_view(|_, cx| {
            let mut shell = Shell::new(
                state.clone(),
                EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            );
            shell.debug_gate = Some(GatePhase::Ready);
            shell
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("sidebar-nav-live").is_some());

        shell.update(cx, |shell, cx| shell.open_scheduled(cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("routine-live-r1").is_some());

        state.update(cx, |state, cx| {
            state.routines[0].routine.runs[0].outcome = holt_proto::RunOutcome::Succeeded;
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("sidebar-nav-live").is_none());
        assert!(cx.debug_bounds("routine-live-r1").is_none());
    }

    #[gpui::test]
    fn nav_menu_and_sidebar_settings_open_their_pages(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| cx.set_global(Theme::default()));
        let state = cx.new(|_| AppState::new());
        let (shell, cx) = cx.add_window_view(|_, cx| {
            let mut shell = Shell::new(
                state,
                EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            );
            shell.debug_gate = Some(GatePhase::Ready);
            shell
        });
        cx.run_until_parked();

        // The "..." trigger on the sidebar's Settings row opens the nav menu.
        let more = cx.debug_bounds("sidebar-nav-menu").unwrap().center();
        cx.simulate_click(more, Default::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("nav-menu-row-0").is_some());
        let scheduled = cx.debug_bounds("nav-menu-row-0").unwrap().center();
        cx.simulate_click(scheduled, Default::default());
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| {
            assert!(matches!(shell.route, Route::Scheduled));
            assert!(shell.nav_menu.closing_since().is_some());
        });

        // Reopen (programmatically — a mid-exit press counts as mounted by
        // design) and open the Chat manager row from the keyboard.
        cx.update(|window, cx| shell.update(cx, |shell, cx| shell.open_nav_menu(window, cx)));
        cx.run_until_parked();
        cx.simulate_keystrokes("down down enter");
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| {
            assert!(matches!(shell.route, Route::ChatManager));
            assert!(shell.nav_menu.closing_since().is_some());
        });

        // Esc closes without navigating.
        cx.update(|window, cx| shell.update(cx, |shell, cx| shell.open_nav_menu(window, cx)));
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| {
            assert!(matches!(shell.route, Route::ChatManager));
            assert!(shell.nav_menu.closing_since().is_some());
        });

        // Settings sits at the sidebar column's bottom.
        let settings = cx.debug_bounds("sidebar-settings").unwrap().center();
        cx.simulate_click(settings, Default::default());
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| {
            assert!(matches!(shell.route, Route::ChatManager));
            assert_eq!(shell.settings_section, Some(SettingsSection::General));
        });
        assert!(cx.debug_bounds("nav-menu-card").is_none());
        assert!(cx.debug_bounds("settings-dialog").is_some());
        assert!(cx.debug_bounds("sidebar-settings").is_some());

        // The usage page opens from the "..." nav menu (usage is not a
        // Settings section and no longer has a sidebar icon of its own).
        shell.update(cx, |shell, cx| shell.close_settings(cx));
        cx.run_until_parked();

        // The nav menu's "..." rides the sidebar's Settings row now — the
        // trigger is a sidebar footer control, not titlebar chrome. The
        // keyboard path opens it: a trigger click right after another close
        // lands while the dying card is still mounted (its exit runs on the
        // wall clock, which a parked test never advances), so the press-note
        // logic would read the reopen as a dismissal.
        cx.update(|window, cx| shell.update(cx, |shell, cx| shell.open_nav_menu(window, cx)));
        cx.run_until_parked();
        cx.simulate_keystrokes("down down down enter");
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| {
            assert!(matches!(shell.route, Route::Usage));
            assert_eq!(*shell.nav.current(), NavEntry::Usage);
            assert!(shell.nav_menu.closing_since().is_some());
        });
    }

    // ---- navigation history (titlebar back/forward) ----

    fn chat(id: &str) -> NavEntry {
        NavEntry::Chat(id.to_string())
    }

    #[test]
    fn nav_history_starts_with_nothing_to_walk() {
        let nav = NavHistory::new(chat(""));
        assert!(!nav.can_back());
        assert!(!nav.can_forward());
        assert_eq!(*nav.current(), chat(""));
    }

    #[test]
    fn nav_push_then_back_and_forward() {
        let mut nav = NavHistory::new(chat("a"));
        nav.push(chat("b"));
        nav.push(NavEntry::Settings(SettingsSection::Providers));
        assert!(nav.can_back());
        assert!(!nav.can_forward());

        // Back walks toward the oldest entry without dropping anything.
        assert_eq!(
            nav.back(),
            Some(chat("b")),
            "back lands on the previous route"
        );
        assert_eq!(nav.back(), Some(chat("a")));
        assert!(!nav.can_back());
        assert!(nav.can_forward());
        assert_eq!(nav.back(), None, "past the oldest entry is a no-op");

        // Forward retraces the same path.
        assert_eq!(nav.forward(), Some(chat("b")));
        assert_eq!(
            nav.forward(),
            Some(NavEntry::Settings(SettingsSection::Providers))
        );
        assert!(!nav.can_forward());
        assert_eq!(nav.forward(), None);
    }

    #[test]
    fn nav_push_dedups_the_current_route() {
        let mut nav = NavHistory::new(chat("a"));
        nav.push(chat("a"));
        nav.push(chat("a"));
        assert_eq!(nav.len(), 1, "re-selecting the current route never stacks");
        nav.push(NavEntry::Settings(SettingsSection::Appearance));
        nav.push(NavEntry::Settings(SettingsSection::Appearance));
        assert_eq!(nav.len(), 2);
    }

    #[test]
    fn nav_push_truncates_the_forward_branch() {
        // a → b → c, back to a, then push d: the b/c branch is gone (browser
        // semantics — holt's memory history PUSH truncates entries ahead).
        let mut nav = NavHistory::new(chat("a"));
        nav.push(chat("b"));
        nav.push(chat("c"));
        nav.back();
        nav.back();
        assert_eq!(*nav.current(), chat("a"));
        assert!(nav.can_forward());
        nav.push(chat("d"));
        assert!(!nav.can_forward(), "the old branch is unreachable");
        assert_eq!(nav.len(), 2);
        assert_eq!(nav.back(), Some(chat("a")));
        assert_eq!(nav.forward(), Some(chat("d")));
    }

    #[test]
    fn nav_replace_swaps_in_place() {
        // The boot auto-select replaces the untouched canvas entry, so Back
        // stays disabled after landing in the last-used chat.
        let mut nav = NavHistory::new(chat(""));
        nav.replace(chat("boot"));
        assert_eq!(nav.len(), 1);
        assert_eq!(*nav.current(), chat("boot"));
        assert!(!nav.can_back());
    }

    #[test]
    fn nav_settings_sections_are_distinct_entries() {
        let mut nav = NavHistory::new(chat("a"));
        nav.push(NavEntry::Settings(SettingsSection::Providers));
        nav.push(NavEntry::Settings(SettingsSection::Shortcuts));
        assert_eq!(nav.len(), 3, "section changes are navigations");
        assert_eq!(
            nav.back(),
            Some(NavEntry::Settings(SettingsSection::Providers))
        );
        assert_eq!(nav.back(), Some(chat("a")));
    }

    #[gpui::test]
    fn settings_opens_as_a_dialog_over_the_conversation(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| cx.set_global(Theme::default()));
        let state = cx.new(|_| AppState::new());
        let (shell, cx) = cx.add_window_view(|_, cx| {
            let mut shell = Shell::new(
                state,
                EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            );
            shell.debug_gate = Some(GatePhase::Ready);
            shell.route = Route::Chat;
            shell
        });
        cx.simulate_resize(gpui::size(px(1280.0), px(800.0)));
        cx.run_until_parked();

        let settings = cx.debug_bounds("sidebar-settings").unwrap().center();
        cx.simulate_click(settings, Default::default());
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| {
            assert!(matches!(shell.route, Route::Chat));
            assert_eq!(shell.settings_section, Some(SettingsSection::General));
        });
        assert!(cx.debug_bounds("settings-dialog").is_some());
        assert!(cx.debug_bounds("sidebar-settings").is_some());
        assert!(cx.debug_bounds("settings-nav-general").is_some());
        assert!(cx.debug_bounds("settings-dialog-close").is_some());

        let appearance = cx.debug_bounds("settings-nav-appearance").unwrap().center();
        cx.simulate_click(appearance, Default::default());
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| {
            assert_eq!(shell.settings_section, Some(SettingsSection::Appearance));
            assert!(matches!(shell.route, Route::Chat));
        });

        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| {
            assert!(shell.settings_section.is_none());
            assert!(matches!(shell.route, Route::Chat));
            assert_eq!(
                shell.nav.len(),
                1,
                "opening and closing the settings dialog must not push history entries"
            );
        });
        assert!(cx.debug_bounds("settings-dialog").is_none());
        assert!(cx.debug_bounds("sidebar-settings").is_some());

        cx.update(|_, cx| {
            shell.update(cx, |shell, cx| {
                shell.open_settings(SettingsSection::Providers, cx);
            });
        });
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| {
            assert_eq!(shell.settings_section, Some(SettingsSection::Providers));
            assert_eq!(shell.nav.len(), 1);
        });
        let close = cx.debug_bounds("settings-dialog-close").unwrap().center();
        cx.simulate_click(close, Default::default());
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| {
            assert!(shell.settings_section.is_none());
            assert!(matches!(shell.route, Route::Chat));
        });
    }

    #[gpui::test]
    fn settings_dialog_stacks_dropdowns_and_nested_modals_above_its_scrim(
        cx: &mut gpui::TestAppContext,
    ) {
        const {
            assert!(popover::MENU_PRIORITY < popover::OVERLAY_PRIORITY);
            assert!(popover::OVERLAY_PRIORITY < popover::SETTINGS_DIALOG_PRIORITY);
            assert!(popover::SETTINGS_DIALOG_PRIORITY < popover::ABOVE_SETTINGS_PRIORITY);
            assert!(popover::ABOVE_SETTINGS_PRIORITY < popover::MODAL_PRIORITY);
            assert!(popover::MODAL_PRIORITY < popover::ABOVE_MODAL_PRIORITY);
            assert!(popover::ABOVE_MODAL_PRIORITY < popover::NOTICE_PRIORITY);
        }

        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_path_buf();
        cx.update(|cx| {
            cx.set_global(Theme::default());
            cx.set_reduce_motion(true);
            crate::settings::init(crate::settings::UiSettings::default(), data_dir, cx);
        });
        let state = cx.new(|_| AppState::new());
        let (shell, cx) = cx.add_window_view(|_, cx| {
            let mut shell = Shell::new(
                state,
                EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            );
            shell.debug_gate = Some(GatePhase::Ready);
            shell.route = Route::Chat;
            shell
        });
        cx.simulate_resize(gpui::size(px(1280.0), px(800.0)));
        cx.run_until_parked();

        let settings = cx.debug_bounds("sidebar-settings").unwrap().center();
        cx.simulate_click(settings, Default::default());
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| {
            assert_eq!(shell.settings_section, Some(SettingsSection::General));
        });

        // Palettes and chat-pane shortcuts do not open behind/over Settings.
        cx.dispatch_action(NewSession);
        cx.dispatch_action(AddSpacePalette);
        cx.dispatch_action(OpenFileLookup);
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| {
            assert!(shell.new_chat_picker.is_none());
            assert!(shell.add_space.is_none());
            assert!(shell.file_lookup.is_none());
        });

        // Dropdown inside Settings must paint and hit-test above the dialog scrim.
        let language_trigger = cx
            .debug_bounds("interface-language-dropdown")
            .expect("language dropdown renders in General")
            .center();
        cx.simulate_click(language_trigger, Default::default());
        cx.run_until_parked();
        let option = cx
            .debug_bounds("interface-language-option-1")
            .expect("language option renders above settings dialog")
            .center();
        let before = cx.update(|_, cx| crate::settings::current(cx).interface_language);
        cx.simulate_click(option, Default::default());
        cx.run_until_parked();
        let after = cx.update(|_, cx| crate::settings::current(cx).interface_language);
        assert_eq!(before, None);
        assert_eq!(
            after.as_deref(),
            Some("en-US"),
            "clicking the dropdown option must not be swallowed by the settings scrim"
        );
        shell.read_with(cx, |shell, _| {
            assert_eq!(
                shell.settings_section,
                Some(SettingsSection::General),
                "picking a dropdown option keeps Settings open"
            );
        });

        // Clicking a modal's scrim outside the Settings card dismisses only the
        // modal, not Settings underneath it.
        shell.update(cx, |shell, cx| {
            shell.about_dialog = true;
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("about-dialog").is_some());
        cx.simulate_click(gpui::point(px(20.0), px(20.0)), Default::default());
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| {
            assert!(!shell.about_dialog);
            assert_eq!(
                shell.settings_section,
                Some(SettingsSection::General),
                "dismissing a higher modal must not close Settings"
            );
        });

        // Clicking the Settings scrim directly now dismisses Settings.
        cx.simulate_click(gpui::point(px(20.0), px(20.0)), Default::default());
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| {
            assert!(shell.settings_section.is_none());
        });
    }

    /// The empty canvas is the composer: it sits on the conversation column's
    /// vertical middle (equal spacers above and below), not docked at the
    /// bottom. A regression here would silently restore the old bottom row.
    #[gpui::test]
    fn the_empty_canvas_centres_the_composer(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| cx.set_global(Theme::default()));
        let state = cx.new(|_| AppState::new());
        let (_shell, cx) = cx.add_window_view(|_, cx| {
            let mut shell = Shell::new(
                state.clone(),
                EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            );
            shell.debug_gate = Some(GatePhase::Ready);
            shell
        });
        cx.run_until_parked();
        let selected = state.update(&mut *cx, |state, _| state.selected_chat.clone());
        assert!(selected.is_none(), "this test needs the empty canvas");

        let column = cx
            .debug_bounds("chat-dropzone")
            .expect("conversation column");
        let composer = cx.debug_bounds("composer-column").expect("composer");
        let drift = f32::from(composer.center().y - column.center().y).abs();
        assert!(
            drift <= 1.0,
            "the empty canvas centres the composer (drift {drift}px)"
        );
        // It is the middle of the page, not merely off the bottom edge.
        assert!(
            composer.top() > column.top() + px(40.0),
            "composer sits below the titlebar, not against it"
        );
    }

    #[gpui::test]
    fn errored_session_keeps_the_status_strip_empty(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| cx.set_global(Theme::default()));
        let now = Utc::now();
        let state = cx.new(|_| {
            let mut state = AppState::new();
            state.selected_chat = Some("c-errored".into());
            state.chats.push(holt_proto::Chat {
                id: "c-errored".into(),
                device_id: "d".into(),
                title: Some("Broken run".into()),
                title_source: Default::default(),
                title_task_started: false,
                archived: false,
                pinned: false,
                cwd: None,
                branch: None,
                checkout_id: None,
                source_context: None,
                config: None,
                last_message_preview: None,
                last_message_at: Some(now),
                created_at: now,
                space_id: None,
                last_seen_at: None,
                room_gen: None,
                compact_before_next_turn: false,
                plan_mode: None,
                worktree: None,
                provider_mode: false,
                routine_run: None,
                goal: None,
            });
            state.sessions.push(holt_proto::Session {
                chat_id: "c-errored".into(),
                device_id: "d".into(),
                status: holt_proto::SessionStatus::Errored,
                started_at: Some(now),
                updated_at: now,
            });
            state
        });
        let (_shell, cx) = cx.add_window_view(|_, cx| {
            let mut shell = Shell::new(
                state.clone(),
                EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            );
            shell.debug_gate = Some(GatePhase::Ready);
            shell
        });
        cx.run_until_parked();

        assert_eq!(
            state.read_with(cx, |s, _| s.indicator_for("c-errored", now)),
            Indicator::Errored
        );
        let strip = cx
            .debug_bounds("status-strip")
            .expect("reserved status strip");
        assert_eq!(f32::from(strip.size.height), Theme::STATUS_STRIP_HEIGHT);
        assert!(cx.debug_bounds("status-strip-sending").is_none());
    }

    /// Top-right notices sit in their own higher-priority overlay at the
    /// top-right corner — covering the top of Chat Controls rather than
    /// stacking underneath it or pushing it downward — and intercept pointer
    /// events in the overlap while visible.
    #[gpui::test]
    fn notices_overlay_chat_controls_at_top_right(cx: &mut gpui::TestAppContext) {
        let _locale = crate::i18n::tests::locale_lock();
        cx.update(|cx| {
            cx.set_global(Theme::default());
            crate::motion::set_reduced_motion(cx, true);
        });
        let now = Utc::now();
        let state = cx.new(|_| {
            let mut state = AppState::new();
            state.spaces.push(holt_proto::Space {
                id: "space-1".into(),
                device_id: "d".into(),
                name: Some("holt".into()),
                path: "/tmp/holt".into(),
                git_detected: true,
                git_checked_at: None,
                checkout_id: None,
                created_at: now,
            });
            state.selected_chat = Some("c-overlay".into());
            state.chats.push(holt_proto::Chat {
                id: "c-overlay".into(),
                device_id: "d".into(),
                title: Some("Overlay".into()),
                title_source: Default::default(),
                title_task_started: false,
                archived: false,
                pinned: false,
                cwd: Some("/tmp/holt".into()),
                branch: Some("main".into()),
                checkout_id: None,
                source_context: None,
                config: None,
                last_message_preview: None,
                last_message_at: Some(now),
                created_at: now,
                space_id: Some("space-1".into()),
                last_seen_at: None,
                room_gen: None,
                compact_before_next_turn: false,
                plan_mode: None,
                worktree: None,
                provider_mode: false,
                routine_run: None,
                goal: None,
            });
            state
        });
        let (shell, visual) = cx.add_window_view(|_, cx| {
            let mut shell = Shell::new(
                state.clone(),
                EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            );
            shell.debug_gate = Some(GatePhase::Ready);
            shell.settings.sidebar_collapsed = true;
            shell.settings.state_card_expanded = true;
            shell.chat_controls_snapshot_seen = true;
            shell.chat_controls_changes.push(holt_proto::CheckoutDiff {
                checkout_id: "checkout-1".into(),
                device_id: "d".into(),
                cwd: "/tmp/holt".into(),
                patch: String::new(),
                files: Vec::new(),
                additions: 0,
                deletions: 0,
                truncated: false,
                branch: Some("main".into()),
                head_sha: Some("a".repeat(40)),
                checksum: "chk".into(),
                updated_at: now,
            });
            shell
        });
        visual.simulate_resize(gpui::size(px(1280.0), px(800.0)));
        visual.run_until_parked();

        let panel_before = visual
            .debug_bounds("chat-controls-panel")
            .expect("chat controls panel");
        let changes_row = visual
            .debug_bounds("chat-controls-changes-open")
            .expect("changes row");

        shell.update(visual, |shell, cx| {
            shell.push_holt_notice(
                HoltNoticeKind::Success,
                "Rewound the conversation.".into(),
                cx,
            );
        });
        visual.run_until_parked();

        let panel_after = visual
            .debug_bounds("chat-controls-panel")
            .expect("chat controls panel stays mounted");
        assert_eq!(
            panel_after, panel_before,
            "notices never push Chat Controls down"
        );
        let notice = visual
            .debug_bounds("holt-notice-card-0")
            .expect("top-right notice card");
        assert_eq!(notice.top(), panel_after.top());
        assert_eq!(notice.right(), panel_after.right());

        // Click inside the overlapping band of the notice and Changes row:
        // the notice absorbs the click and dismisses without opening the pane.
        assert!(
            notice.bottom() > changes_row.top(),
            "notice overlaps the upper part of Changes row: {notice:?} vs {changes_row:?}"
        );
        let overlap = gpui::point(changes_row.center().x, notice.bottom() - px(2.0));
        visual.simulate_click(overlap, Default::default());
        visual.run_until_parked();
        shell.read_with(visual, |shell, cx| {
            assert!(shell.holt_notices.is_empty(), "click dismissed the notice");
            assert!(
                !shell.right_pane_open(cx),
                "overlay blocked the click from reaching Changes beneath it"
            );
        });

        // Once the notice is gone, clicking the same point reaches Changes.
        visual.simulate_click(overlap, Default::default());
        visual.run_until_parked();
        shell.read_with(visual, |shell, cx| {
            assert!(shell.right_pane_open(cx), "Changes opens once uncovered");
        });
    }
}
