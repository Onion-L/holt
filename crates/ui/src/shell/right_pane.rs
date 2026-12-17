//! The right pane: surface tabs (diffs, terminals, subagent transcripts),
//! drag-reorder, and the surface picker. Child module of `shell` so it renders
//! straight off `Shell`'s private state.

use super::*;
use crate::i18n::t;
use std::borrow::Cow;

/// Maximum width the right pane may occupy while retaining the conversation
/// floor. On unusually small windows this deliberately falls below the right
/// pane's preferred minimum: the chat remains usable and the side surface
/// yields the scarce space.
pub(super) fn right_pane_max_width(viewport: f32, sidebar: f32) -> f32 {
    (viewport - sidebar - CHAT_PANEL_MIN).max(0.0)
}

/// Width used by right-pane takeover. Unlike manual resizing, takeover is
/// intentionally allowed to consume the conversation column completely.
pub(super) fn right_pane_takeover_width(viewport: f32, sidebar: f32) -> f32 {
    (viewport - sidebar).max(0.0)
}

/// Local `HH:MM` for a process log header. `started_at` is unix millis.
fn process_log_clock(started_at: u64) -> String {
    chrono::DateTime::from_timestamp_millis(started_at as i64)
        .map(|utc| {
            utc.with_timezone(&chrono::Local)
                .format("%H:%M")
                .to_string()
        })
        .unwrap_or_default()
}

/// One right-pane surface tab (t3code RightPanelSurface, narrowed to our two
/// kinds): a git-diff page (each tab its own [`Changes`] viewer — multiple
/// diff panels, user request) or one embedded terminal keyed by its
/// [`TerminalPanel`] tab key. `Picker` is the empty surface chooser.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum RightSurface {
    #[default]
    Picker,
    Diff(u64),
    Terminal(u64),
    /// A subagent's transcript, read-only (per-subagent viz) — the handle
    /// keys [`Shell::subagent_tabs`].
    Subagent(u64),
    /// One continued conversation (dynamic-orchestration task 12): the
    /// finished child's transcript as the read-only prefix, the task's own
    /// turns below, and the tab's own input, stop, and continue — the
    /// handle keys [`Shell::task_tabs`].
    Task(u64),
    /// A Space-owned file contents tab (ADR-file-editing-state-belongs-to-spaces) — the handle keys
    /// [`Shell::file_state`]'s tabs for the CURRENT space, not any chat.
    File(u64),
    /// The Git panel (ticket 03): the chat's live working-tree status,
    /// read-only for now — the handle keys [`Shell::git_panels`].
    Git(u64),
    /// A Turn's read-only change review (ADR-turn-change-sets-and-review ticket 04): the per-file
    /// unified diff from the Turn's immutable (or live) before/after pair —
    /// the handle keys [`Shell::turn_reviews`]. One companion surface: a new
    /// file selection re-aims it, never stacks.
    TurnReview(u64),
    /// A background process's read-only output log. The handle keys
    /// [`Shell::process_logs`].
    ProcessLog(u64),
    /// The File surface itself (picker card / `+` row): the far-right tree
    /// plus the Space's file tabs in the shared contents area. Never a strip
    /// chip — [`Shell::resolved_right_active`] shows it as the Space's live
    /// tab when one exists, and as the pick-a-file empty state when not.
    Files,
    /// The selected chat's latest main-run model Context.
    ContextUsage,
}

/// Per-chat panel open flags (holt parity: `sessionPanels` — the terminal and
/// changes panels open *per session*, in memory only; heights and every other
/// persisted setting stay global).
///
/// Everything defaults CLOSED — the right pane included (user request,
/// revising the earlier default-open: it popped open on every session you
/// visited). Opening is an explicit act, remembered per chat for the rest of
/// the app run; a fresh open with no surface tabs lands on the picker.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ChatPanels {
    pub terminal_open: bool,
    /// Right pane visible (the surface host — historically the Changes pane).
    pub changes_open: bool,
    /// Which surface tab renders; validated against the live tab list each
    /// frame (a closed tab falls back gracefully).
    pub right_active: RightSurface,
}

/// The session-scoped panel map. Keys are chat ids; the new-chat canvas uses
/// the empty key. Not persisted — a fresh app starts with everything closed.
#[derive(Debug, Default)]
pub struct SessionPanels {
    map: std::collections::HashMap<String, ChatPanels>,
}

impl SessionPanels {
    pub fn get(&self, key: &str) -> ChatPanels {
        self.map.get(key).copied().unwrap_or_default()
    }

    /// Flip the terminal flag for `key`; returns the new value.
    pub fn toggle_terminal(&mut self, key: &str) -> bool {
        let entry = self.map.entry(key.to_string()).or_default();
        entry.terminal_open = !entry.terminal_open;
        entry.terminal_open
    }

    /// Flip the changes flag for `key`; returns the new value.
    pub fn toggle_changes(&mut self, key: &str) -> bool {
        let entry = self.map.entry(key.to_string()).or_default();
        entry.changes_open = !entry.changes_open;
        entry.changes_open
    }

    /// Mutate `key`'s flags in place (right-pane surface bookkeeping).
    pub fn update(&mut self, key: &str, f: impl FnOnce(&mut ChatPanels)) {
        f(self.map.entry(key.to_string()).or_default());
    }
}

/// Drag marker for the right-pane resize handle.
pub(super) struct RightPaneResize;

/// The dragged surface-tab payload (strip reorder).
pub(super) struct RightTabDrag {
    panel_key: String,
    from: usize,
    title: SharedString,
}

/// Live drag-over state for the surface-tab strip — the terminal drawer's
/// [`crate::terminal::panel`] DragState, ported: `epoch` keys the 150ms
/// slide-animation restarts as the hovered slot changes.
pub(super) struct RightTabDragState {
    from: usize,
    over: usize,
    epoch: usize,
    prev_over: usize,
}

/// Ghost chip following the pointer while a surface tab drags.
struct SurfaceTabGhost {
    title: SharedString,
}

impl Render for SurfaceTabGhost {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx);
        div()
            .h(px(24.0))
            .w(px(112.0))
            .px(px(8.0))
            .flex()
            .items_center()
            .rounded(px(6.0))
            .bg(theme.surface_raised)
            .border_1()
            .border_color(theme.border_strong)
            .text_size(crate::typography::ui_rems(11.5))
            .text_color(theme.text)
            .opacity(0.85)
            .child(div().truncate().child(self.title.clone()))
    }
}

impl Shell {
    fn context_usage_panel(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<crate::chat_usage::ContextUsagePanel> {
        if let Some(panel) = &self.context_usage {
            return panel.clone();
        }
        let panel = cx.new(|cx| crate::chat_usage::ContextUsagePanel::new(self.state.clone(), cx));
        self.context_usage = Some(panel.clone());
        panel
    }

    /// The usage card's report action: one reusable Context tab per chat,
    /// opened through the same right-pane host as the other surfaces.
    pub(super) fn open_context_usage(&mut self, cx: &mut Context<Self>) {
        self.context_usage_panel(cx);
        let key = self.panel_key(cx);
        let tabs = self.right_tabs.entry(key).or_default();
        if !tabs.contains(&RightSurface::ContextUsage) {
            tabs.push(RightSurface::ContextUsage);
        }
        if !self.right_pane_open(cx) {
            self.toggle_right_pane(cx);
        }
        self.set_right_active(RightSurface::ContextUsage, cx);
        let state = self.state.clone();
        cx.spawn(async move |_, cx| {
            crate::chat_usage::request_context_preview(state.downgrade(), cx).await
        })
        .detach();
    }

    pub(super) fn right_terminal_panel(&mut self, cx: &mut Context<Self>) -> Entity<TerminalPanel> {
        if let Some(terminal) = &self.right_terminal {
            return terminal.clone();
        }
        let terminal = cx.new(|cx| TerminalPanel::new(self.state.clone(), cx));
        terminal.update(cx, |panel, cx| panel.set_embedded(true, cx));
        cx.observe(&terminal, |this, terminal, cx| {
            let key = this.panel_key(cx);
            let summaries = terminal.read(cx).tab_summaries(cx);
            let stored = this.right_tabs.entry(key.clone()).or_default();
            let terminals_before = stored
                .iter()
                .filter(|s| matches!(s, RightSurface::Terminal(_)))
                .count();
            stored.retain(|surface| match surface {
                RightSurface::Terminal(id) => summaries.iter().any(|(key, _, _)| key == id),
                _ => true,
            });
            // A terminal tab the panel closed on its own (its drawer's ×, a
            // middle click, a confirmed close) leaves through here: a close
            // that emptied the strip closes the pane like any other.
            let terminals_after = stored
                .iter()
                .filter(|s| matches!(s, RightSurface::Terminal(_)))
                .count();
            let closed_one = terminals_after < terminals_before;
            for (id, _, _) in summaries {
                let surface = RightSurface::Terminal(id);
                if !stored.contains(&surface) {
                    stored.push(surface);
                }
            }
            if matches!(
                this.panels.get(&key).right_active,
                RightSurface::Terminal(_)
            ) && let Some(id) = terminal.read(cx).active_key(cx)
            {
                this.panels
                    .update(&key, |p| p.right_active = RightSurface::Terminal(id));
            }
            cx.notify();
            if closed_one {
                this.collapse_right_pane_if_empty(cx);
            }
        })
        .detach();
        self.right_terminal = Some(terminal.clone());
        terminal
    }

    /// The right pane's surface tabs in the STORED (drag-reorderable) order —
    /// `(surface, title)`; entries whose backing tab/entity is gone are
    /// skipped. The Space's FILE tabs lead the strip (ADR-file-editing-state-belongs-to-spaces): they stay
    /// put across Chat switches while the Chat-owned views swap.
    pub(super) fn right_surface_rows(&self, cx: &App) -> Vec<(RightSurface, SharedString)> {
        let mut rows: Vec<(RightSurface, SharedString)> = self
            .file_space_key(cx)
            .and_then(|space| self.file_state_row(&space))
            .unwrap_or_default();
        let key = self.panel_key(cx);
        let stored: &[RightSurface] = self
            .right_tabs
            .get(&key)
            .map(|v| v.as_slice())
            .unwrap_or(&[]);
        let terminals: Vec<(u64, SharedString, bool)> = self
            .right_terminal
            .as_ref()
            .map(|t| t.read(cx).tab_summaries(cx))
            .unwrap_or_default();
        let stored_rows: Vec<(RightSurface, SharedString)> = stored
            .iter()
            .filter_map(|surface| match surface {
                RightSurface::Diff(id) => self
                    .diffs
                    .get(id)
                    // Contextual title (user request): the pane's scope
                    // label, or the pinned commit's subject.
                    .map(|changes| (*surface, changes.read(cx).tab_title())),
                RightSurface::Terminal(tab) => terminals
                    .iter()
                    .find(|(k, _, _)| k == tab)
                    .map(|(_, title, _)| (*surface, title.clone())),
                RightSurface::Subagent(id) => self
                    .subagent_tabs
                    .get(id)
                    .map(|tab| (*surface, tab.title.clone())),
                RightSurface::Task(id) => self.task_tabs.get(id).map(|tab| {
                    let tab = tab.read(cx);
                    (*surface, tab.title.clone())
                }),
                RightSurface::ProcessLog(id) => self
                    .process_logs
                    .get(id)
                    .map(|tab| (*surface, tab.title.clone())),
                RightSurface::Git(id) => self.git_panels.get(id).map(|_| {
                    (
                        *surface,
                        SharedString::from(t!("terminal_panel.surface.git")),
                    )
                }),
                RightSurface::TurnReview(id) => self.turn_reviews.get(id).map(|_| {
                    (
                        *surface,
                        SharedString::from(t!("terminal_panel.surface.review")),
                    )
                }),
                RightSurface::Picker => None,
                RightSurface::File(id) => self
                    .file_space_key(cx)
                    .and_then(|space| {
                        self.file_state
                            .space(&space)
                            .and_then(|tabs| tabs.find(*id))
                    })
                    .map(|tab| (*surface, tab.title().into())),
                // Not a strip chip — the Space's file tabs represent it.
                RightSurface::Files => None,
                RightSurface::ContextUsage => Some((
                    *surface,
                    SharedString::from(t!("conversation_transcript.usage.title")),
                )),
            })
            .collect();
        rows.extend(stored_rows);
        rows
    }

    /// Drag-reorder a surface tab within this chat's strip. File tabs are
    /// Space-owned and private views are Chat-owned — a drag may reorder
    /// within one owner's run, never move a tab across the boundary.
    pub(super) fn reorder_right_tabs(&mut self, from: usize, to: usize, cx: &mut Context<Self>) {
        let key = self.panel_key(cx);
        let rows = self.right_surface_rows(cx);
        let (Some((source, _)), Some((target, _))) = (rows.get(from), rows.get(to)) else {
            return;
        };
        let is_file = |surface: &RightSurface| matches!(surface, RightSurface::File(_));
        if is_file(source) != is_file(target) {
            return;
        }
        if let (RightSurface::File(from_id), RightSurface::File(to_id)) = (source, target) {
            let Some(space) = self.file_space_key(cx) else {
                return;
            };
            let tabs = self.file_state.get(&space);
            let (Some(from), Some(to)) = (tabs.position(*from_id), tabs.position(*to_id)) else {
                return;
            };
            if from != to {
                let tab = tabs.tabs.remove(from);
                tabs.tabs.insert(to, tab);
                cx.notify();
            }
            self.persist_file_navigation(cx);
            return;
        }
        if let Some(tabs) = self.right_tabs.get_mut(&key)
            && let Some(from) = tabs.iter().position(|surface| surface == source)
            && let Some(to) = tabs.iter().position(|surface| surface == target)
            && from != to
        {
            let surface = tabs.remove(from);
            tabs.insert(to, surface);
            cx.notify();
        }
    }

    /// Track the hovered drop slot mid-drag (the terminal drawer's
    /// `update_drag_over`, ported: epoch bumps restart the slide tween).
    pub(super) fn update_right_tab_drag_over(
        &mut self,
        from: usize,
        over: usize,
        cx: &mut Context<Self>,
    ) {
        match &mut self.right_tab_drag {
            Some(drag) if drag.over != over => {
                drag.prev_over = drag.over;
                drag.over = over;
                drag.epoch += 1;
                cx.notify();
            }
            Some(_) => {}
            None => {
                self.right_tab_drag = Some(RightTabDragState {
                    from,
                    over,
                    epoch: 0,
                    prev_over: from,
                });
                cx.notify();
            }
        }
    }

    /// The surface that actually renders: the stored pick when it still
    /// exists, else the first remaining tab, else the picker. Terminal keys
    /// go stale when their tab closes/exits — never render a dead surface.
    /// The File surface normalizes to the Space's live selected tab so the
    /// strip highlights the chip that is actually showing; with no live tab
    /// it stays [`RightSurface::Files`] (the pick-a-file empty state).
    pub(super) fn resolved_right_active(&self, cx: &App) -> RightSurface {
        let picked = match self.panels.get(&self.panel_key(cx)).right_active {
            RightSurface::Files => self
                .file_space_key(cx)
                .and_then(|space| {
                    let id = self.file_state.active(&space)?;
                    self.file_state
                        .space(&space)
                        .and_then(|tabs| tabs.find(id))
                        .map(|tab| RightSurface::File(tab.id))
                })
                .unwrap_or(RightSurface::Files),
            picked => picked,
        };
        let rows = self.right_surface_rows(cx);
        let exists = match picked {
            RightSurface::Picker => false,
            // The bare File surface is always renderable (its empty state
            // points at the tree); every other surface must still exist.
            RightSurface::Files => true,
            surface => rows.iter().any(|(s, _)| *s == surface),
        };
        if exists {
            picked
        } else {
            rows.first()
                .map(|(s, _)| *s)
                .unwrap_or(RightSurface::Picker)
        }
    }

    pub(super) fn set_right_active(&mut self, surface: RightSurface, cx: &mut Context<Self>) {
        let key = self.panel_key(cx);
        self.panels.update(&key, |p| p.right_active = surface);
        match surface {
            RightSurface::Terminal(tab) => {
                let panel = self.right_terminal_panel(cx);
                panel.update(cx, |panel, cx| panel.select_tab_by_key(tab, cx));
            }
            RightSurface::Diff(id) => {
                if let Some(changes) = self.diffs.get(&id).cloned() {
                    changes.update(cx, |changes, cx| changes.ensure_content(cx));
                }
            }
            // The tab's feed (watch or snapshot) runs from open to close —
            // activation needs no revalidation.
            RightSurface::Subagent(_) => {}
            // Same shape: the task's watches run from open to close; the
            // tab's own status reads the cached list frame.
            RightSurface::Task(_) => {}
            // The log's subscription runs from open to close.
            RightSurface::ProcessLog(_) => {}
            // The Git panel's History view refreshes on visibility
            // (ticket 07), so activation pokes the panel.
            RightSurface::Git(id) => {
                if let Some(panel) = self.git_panels.get(&id).cloned() {
                    panel.update(cx, |panel, cx| panel.ensure_visible(cx));
                }
            }
            // The review's fetch runs on aim; activation is display-only.
            RightSurface::TurnReview(_) => {}
            // File tabs are Space-owned: activation records the space's
            // selected tab (the strip's duplicate-open identity).
            RightSurface::File(id) => {
                if let Some(space) = self.file_space_key(cx) {
                    self.file_state.set_active(&space, id);
                    self.persist_file_navigation(cx);
                }
            }
            // The File surface shows the Space's own selection; there is no
            // per-tab bookkeeping. Opening the tree column is the caller's
            // (the picker action) — a restored pick must not pop the tree.
            RightSurface::Files => {}
            RightSurface::ContextUsage => {}
            RightSurface::Picker => {}
        }
        cx.notify();
    }

    /// The `+` menu's Diff row: every click opens a FRESH diff tab with its
    /// own scope/base selection (multiple diff panels, user request).
    pub(super) fn add_diff_surface(&mut self, cx: &mut Context<Self>) {
        let changes = cx.new(|cx| Changes::new(self.state.clone(), cx));
        self.register_diff_surface(changes, cx);
    }

    /// Chat Controls' Changes row click: open — or re-aim and activate —
    /// THE canonical working-tree diff tab registered for this panel. Reuse
    /// is keyed on the panel alone, never by scanning scopes: a scan would
    /// hijack the `+` menu's fresh Working tree tabs, and the `+` menu and
    /// the History/Commit pinned tabs never enter the registry so they are
    /// never re-aimed. No checkout identity is stored either — the entity
    /// re-resolves its content against the selected chat on its own, so a
    /// session-worktree remount (which re-stamps `checkout_id`) re-aims the
    /// same entity where destroying it would leave a dead tab and a
    /// duplicate view.
    pub(super) fn open_chat_controls_changes(&mut self, cx: &mut Context<Self>) {
        // The row lives in the conversation column — the pane it opens into
        // may still be closed.
        if !self.right_pane_open(cx) {
            self.toggle_right_pane(cx);
        }
        let key = self.panel_key(cx);
        let registered = self
            .worktree_diff_tabs
            .get(&key)
            .copied()
            .filter(|id| self.diffs.contains_key(id));
        match registered {
            Some(id) => {
                if let Some(changes) = self.diffs.get(&id).cloned() {
                    // Pull a tab the user walked off the working-tree scope
                    // back (the Git panel's click-to-diff move).
                    changes.update(cx, |changes, cx| changes.view_working_tree(None, cx));
                }
                self.set_right_active(RightSurface::Diff(id), cx);
            }
            None => {
                // A fresh entity defaults to the WorkingTree scope.
                let changes = cx.new(|cx| Changes::new(self.state.clone(), cx));
                let id = self.register_diff_surface(changes, cx);
                self.worktree_diff_tabs.insert(key, id);
            }
        }
    }

    /// A History row click: the commit opens as its own pinned diff tab
    /// (user request).
    pub(super) fn add_commit_diff_surface(
        &mut self,
        commit: holt_proto::GitHistoryCommit,
        cx: &mut Context<Self>,
    ) {
        let changes = cx.new(|cx| Changes::for_commit(self.state.clone(), commit, cx));
        self.register_diff_surface(changes, cx);
    }

    pub(super) fn register_diff_surface(
        &mut self,
        changes: Entity<Changes>,
        cx: &mut Context<Self>,
    ) -> u64 {
        self.diff_seq += 1;
        let id = self.diff_seq;
        let sub = cx.subscribe(&changes, |this: &mut Self, _, event, cx| match event {
            ChangesEvent::OpenCommit(commit) => {
                this.add_commit_diff_surface(commit.clone(), cx);
            }
        });
        self.diffs.insert(id, changes);
        self.diff_subs.insert(id, sub);
        let key = self.panel_key(cx);
        self.right_tabs
            .entry(key)
            .or_default()
            .push(RightSurface::Diff(id));
        self.set_right_active(RightSurface::Diff(id), cx);
        id
    }

    /// The picker's Git card / the `+` menu's Git row (ticket 03): every
    /// click opens a fresh Git panel tab — the checkout's commit graph.
    pub(super) fn add_git_surface(&mut self, cx: &mut Context<Self>) {
        let panel = cx.new(|cx| GitPanel::new(self.state.clone(), cx));
        self.git_seq += 1;
        let id = self.git_seq;
        let sub = cx.subscribe(&panel, move |this: &mut Self, _, event, cx| match event {
            GitPanelEvent::OpenCommit(commit) => {
                // The graph's row click: the same pinned-commit diff tab
                // the Changes pane's History scope opens.
                this.add_commit_diff_surface(commit.clone(), cx);
            }
        });
        self.git_panels.insert(id, panel);
        self.git_subs.insert(id, sub);
        let key = self.panel_key(cx);
        self.right_tabs
            .entry(key)
            .or_default()
            .push(RightSurface::Git(id));
        self.set_right_active(RightSurface::Git(id), cx);
    }

    /// The picker's Terminal card / the `+` menu's Terminal row: every click
    /// opens a fresh embedded terminal tab.
    pub(super) fn add_terminal_surface(&mut self, cx: &mut Context<Self>) {
        if !self.right_pane_open(cx) {
            self.toggle_right_pane(cx);
        }
        let panel = self.right_terminal_panel(cx);
        let opened = panel.update(cx, |panel, cx| panel.open_tab_for_selected(cx));
        if let Some(tab) = opened {
            let key = self.panel_key(cx);
            self.right_tabs
                .entry(key)
                .or_default()
                .push(RightSurface::Terminal(tab));
            self.set_right_active(RightSurface::Terminal(tab), cx);
        }
    }

    /// The titlebar expand button: takeover swaps the conversation column for
    /// the pane (full bleed); collapsing restores the manual width. Both ride
    /// the shared tweens so the transition stays seamless.
    pub(super) fn toggle_right_pane_expand(&mut self, cx: &mut Context<Self>) {
        let from = self.right_target(cx);
        let sidebar_now = self.eval_tween(self.sidebar_tween, self.sidebar_target());
        let from_main = conversation_width(self.viewport_width, sidebar_now, from);
        self.right_pane_expanded = !self.right_pane_expanded;
        let to = self.right_target(cx);
        let right_transition = WidthTween::new(from, to);
        self.right_tween = Some(right_transition);
        self.right_takeover_content_tween = Some(right_transition);
        self.main_takeover_tween = Some(WidthTween::new(
            from_main,
            conversation_width(self.viewport_width, sidebar_now, to),
        ));
        cx.notify();
    }

    /// Spawn-chip events from the primary transcript AND from subagent-tab
    /// transcripts (nested spawns open their own tabs).
    pub(super) fn on_transcript_event(
        &mut self,
        _transcript: Entity<Transcript>,
        event: &TranscriptEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            TranscriptEvent::OpenSubagent {
                chat_id,
                doc_id,
                title,
                frozen,
            } => {
                self.add_subagent_surface(
                    chat_id.clone(),
                    doc_id.clone(),
                    title.clone(),
                    *frozen,
                    cx,
                );
            }
            // A Turn change card's file-row Review affordance
            // (ADR-turn-change-sets-and-review ticket 04): open (or re-aim)
            // the read-only review surface for that file.
            TranscriptEvent::ReviewTurnChanges {
                chat_id,
                message_id,
                path,
            } => {
                self.open_turn_review(chat_id.clone(), message_id.clone(), path.clone(), cx);
            }
            // The card's Restore affordance: confirm in a dialog over the
            // conversation — the review pane stays closed.
            TranscriptEvent::RestoreTurnChanges {
                chat_id,
                message_id,
            } => {
                self.restore_confirm = Some((chat_id.clone(), message_id.clone()));
                cx.notify();
            }
            // The card's Open affordance: the post-Turn file in the
            // workspace file tab (the ordinary file-open path — pinned, not
            // a replaceable preview).
            TranscriptEvent::OpenTurnFile { path } => {
                // The change set's path is repo-relative; the file tab
                // takes an absolute one.
                let Some(root) = self.state.read(cx).search_root() else {
                    return;
                };
                let absolute = root.join(path).to_string_lossy().into_owned();
                self.open_file(absolute, None, true, cx);
            }
            // A skill chip / "Open SKILL.md" affordance: the source file in
            // the workspace file tab — same open path, pinned. The path may
            // point outside the workspace (a personal skill); the engine's
            // read fence admits the skill roots.
            TranscriptEvent::OpenSkillFile { path } => {
                self.open_file(path.clone(), None, true, cx);
            }
            TranscriptEvent::OpenProviderSettings { provider_id } => {
                self.open_provider_settings(provider_id.clone(), cx);
            }
            TranscriptEvent::OpenRoutine { routine_id } => {
                self.open_routine(routine_id.clone(), cx);
            }
            TranscriptEvent::RewindToMessage {
                chat_id,
                message_id,
                text,
            } => {
                self.plan_rewind(chat_id.clone(), message_id.clone(), text.clone(), cx);
            }
            TranscriptEvent::RetryTurnNow { chat_id, retry_id } => {
                self.retry_turn_now(chat_id.clone(), *retry_id, cx);
            }
            TranscriptEvent::StopWorkflow { chat_id, call_id } => {
                self.stop_workflow(chat_id.clone(), call_id.clone(), cx);
            }
            TranscriptEvent::RetryTimelineRecord { chat_id, record_id } => {
                self.retry_timeline_record(chat_id.clone(), record_id.clone(), cx);
            }
            TranscriptEvent::OpenTimelineTask {
                chat_id,
                task_id,
                title,
            } => {
                let access = self
                    .state
                    .read(cx)
                    .tasks
                    .task_row(chat_id, task_id)
                    .map(|row| row.summary.access)
                    .unwrap_or(holt_proto::TaskAccess::Development);
                self.locate_task_surface(
                    chat_id.clone(),
                    task_id.clone(),
                    title.clone(),
                    access,
                    cx,
                );
            }
            TranscriptEvent::RecheckTimelineReport {
                chat_id,
                task_id,
                revision,
            } => {
                self.recheck_timeline_report(chat_id.clone(), task_id.clone(), *revision, cx);
            }
        }
    }

    /// The Turn review companion (ADR-turn-change-sets-and-review ticket 04): ONE review surface,
    /// focused when alive and recreated when closed, then aimed at the
    /// Turn's file — a new selection replaces the active view.
    pub(super) fn restore_turn_changes(
        &mut self,
        chat_id: String,
        message_id: String,
        cx: &mut Context<Self>,
    ) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.push_holt_notice(
                HoltNoticeKind::Error,
                crate::state::engine_not_connected().into(),
                cx,
            );
            return;
        };
        use crate::state::TurnRestoreMark;
        self.state.update(cx, |state, cx| {
            state
                .turn_restores
                .insert(message_id.clone(), TurnRestoreMark::Running);
            cx.notify();
        });
        cx.spawn(async move |this, cx| {
            let (message, mark) =
                crate::turn_review::restore_call(engine, chat_id, message_id.clone(), None).await;
            let kind = if mark == TurnRestoreMark::Restored {
                HoltNoticeKind::Success
            } else {
                HoltNoticeKind::Warning
            };
            let _ = this.update(cx, |this, cx| {
                this.state.update(cx, |state, cx| {
                    // A chat switch or edit cleared the slot mid-flight:
                    // the reply belongs to a card that is gone.
                    if let Some(slot) = state.turn_restores.get_mut(&message_id) {
                        *slot = mark;
                        cx.notify();
                    }
                });
                this.push_holt_notice(kind, message.into(), cx)
            });
        })
        .detach();
    }

    /// Ask the engine what a rewind to just before `message_id` would do,
    /// then show the confirm dialog with that plan. `text` is the row's raw
    /// text — the apply refills the composer draft from it.
    pub(super) fn plan_rewind(
        &mut self,
        chat_id: String,
        message_id: String,
        text: String,
        cx: &mut Context<Self>,
    ) {
        // A queued event from a transcript that is no longer selected is not
        // a new interaction on the current chat.
        if self.state.read(cx).selected_chat.as_deref() != Some(chat_id.as_str()) {
            return;
        }
        self.rewind_epoch = self.rewind_epoch.wrapping_add(1);
        self.rewind_confirm = None;
        let epoch = self.rewind_epoch;
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.push_holt_notice(
                HoltNoticeKind::Error,
                crate::state::engine_not_connected().into(),
                cx,
            );
            return;
        };
        cx.spawn(async move |this, cx| {
            let planned = crate::rewind::rewind_call(engine, chat_id.clone(), message_id).await;
            let _ = this.update(cx, |this, cx| {
                if this.rewind_epoch != epoch
                    || this.state.read(cx).selected_chat.as_deref() != Some(chat_id.as_str())
                {
                    return;
                }
                match planned {
                    Ok(plan) => {
                        this.rewind_confirm = Some(crate::rewind::RewindConfirm {
                            chat_id,
                            message_text: text,
                            plan,
                        });
                        cx.notify();
                    }
                    Err(message) => {
                        // The two stable refusals read as catalog copy; the
                        // rest keep the engine's phrasing.
                        let copy: SharedString = crate::rewind::rewind_refusal_copy(&message)
                            .map(Into::into)
                            .unwrap_or_else(|| {
                                t!(
                                    "conversation_transcript.rewind.failed",
                                    error = message.as_str()
                                )
                                .into_owned()
                                .into()
                            });
                        this.push_holt_notice(HoltNoticeKind::Error, copy, cx);
                    }
                }
            });
        })
        .detach();
    }

    /// A retry banner's Retry now action, for the one backoff its notice
    /// announced. The engine wakes only that sleep; an accepted click can
    /// therefore retire the banner immediately instead of waiting for the
    /// provider's first resumed frame — and only that banner: the reply to
    /// a click drawn for an earlier backoff must not wipe a later one's.
    pub(super) fn retry_turn_now(
        &mut self,
        chat_id: String,
        retry_id: u64,
        cx: &mut Context<Self>,
    ) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.push_holt_notice(
                HoltNoticeKind::Error,
                crate::state::engine_not_connected().into(),
                cx,
            );
            return;
        };
        cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(
                    holt_rpc::methods::RETRY_TURN_NOW,
                    serde_json::json!({ "chatId": chat_id.clone(), "retryId": retry_id }),
                )
                .await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(value)
                    if value
                        .get("accepted")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false) =>
                {
                    this.state.update(cx, |state, cx| {
                        state.clear_turn_retry(&chat_id, retry_id);
                        cx.notify();
                    });
                }
                Ok(_) => {}
                Err(error) => {
                    this.push_holt_notice(HoltNoticeKind::Error, error.to_string().into(), cx)
                }
            });
        })
        .detach();
    }

    /// A workflow row's Stop (ADR-workflows-run-scripts-in-the-background-and-report-by-continuation): the run
    /// row settles from the transcript once the engine cancels it.
    pub(super) fn stop_workflow(
        &mut self,
        chat_id: String,
        call_id: String,
        cx: &mut Context<Self>,
    ) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.push_holt_notice(
                HoltNoticeKind::Error,
                crate::state::engine_not_connected().into(),
                cx,
            );
            return;
        };
        cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(
                    holt_rpc::methods::STOP_WORKFLOW,
                    serde_json::json!({ "chatId": chat_id, "callId": call_id }),
                )
                .await;
            if let Err(error) = result {
                let _ = this.update(cx, |this, cx| {
                    this.push_holt_notice(HoltNoticeKind::Error, error.to_string().into(), cx)
                });
            }
        })
        .detach();
    }

    /// Apply a confirmed rewind. The engine re-derives the staged plan and
    /// refuses if anything moved on since the dialog opened; a refusal's
    /// conflicts re-open the dialog, and an applied rewind returns the
    /// rewound message's text to the composer as a draft.
    pub(super) fn apply_rewind(
        &mut self,
        chat_id: String,
        message_text: String,
        plan_id: String,
        epoch: u64,
        cx: &mut Context<Self>,
    ) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let confirmed =
                crate::rewind::confirm_rewind_call(engine, chat_id.clone(), plan_id).await;
            let _ = this.update(cx, |this, cx| match confirmed {
                Ok(reply) if reply.applied => {
                    this.push_holt_notice(
                        HoltNoticeKind::Success,
                        crate::rewind::rewind_summary(&reply).into(),
                        cx,
                    );
                    this.composer.update(cx, |composer, cx| {
                        composer.refill_after_rewind(&chat_id, &message_text, cx)
                    });
                }
                // Something moved on since the plan: show why instead. A
                // conflict from an abandoned dialog must not follow the user
                // to another chat (or replace a newer plan on this one).
                Ok(plan) => {
                    if this.rewind_epoch != epoch
                        || this.state.read(cx).selected_chat.as_deref() != Some(chat_id.as_str())
                    {
                        return;
                    }
                    this.rewind_confirm = Some(crate::rewind::RewindConfirm {
                        chat_id,
                        message_text,
                        plan,
                    });
                    cx.notify();
                }
                Err(message) => {
                    if this.rewind_epoch != epoch
                        || this.state.read(cx).selected_chat.as_deref() != Some(chat_id.as_str())
                    {
                        return;
                    }
                    // The same refusal mapping the plan's error path uses —
                    // a confirm-time refusal reads like every other.
                    let copy: SharedString = crate::rewind::rewind_refusal_copy(&message)
                        .map(Into::into)
                        .unwrap_or_else(|| {
                            t!(
                                "conversation_transcript.rewind.failed",
                                error = message.as_str()
                            )
                            .into_owned()
                            .into()
                        });
                    this.push_holt_notice(HoltNoticeKind::Error, copy, cx);
                }
            });
        })
        .detach();
    }

    pub(super) fn open_turn_review(
        &mut self,
        chat_id: String,
        message_id: String,
        path: Option<String>,
        cx: &mut Context<Self>,
    ) {
        // The card lives in the conversation column — the pane it opens into
        // may still be closed.
        if !self.right_pane_open(cx) {
            self.toggle_right_pane(cx);
        }
        let companion = self
            .turn_review_id
            .filter(|id| self.turn_reviews.contains_key(id));
        let id = match companion {
            Some(id) => id,
            None => {
                let review = cx.new(|_| crate::turn_review::TurnReview::new(self.state.clone()));
                self.turn_review_seq += 1;
                let id = self.turn_review_seq;
                self.turn_reviews.insert(id, review);
                self.turn_review_id = Some(id);
                let key = self.panel_key(cx);
                self.right_tabs
                    .entry(key)
                    .or_default()
                    .push(RightSurface::TurnReview(id));
                id
            }
        };
        self.set_right_active(RightSurface::TurnReview(id), cx);
        if let Some(review) = self.turn_reviews.get(&id).cloned() {
            review.update(cx, |review, cx| review.aim(&chat_id, &message_id, path, cx));
        }
    }

    /// A spawn chip's "Open subagent": focus the existing tab for that doc,
    /// or open one. `frozen` (subagent done/failed) tries the uploaded
    /// transcript blob first and falls back to the live doc watch; running
    /// subagents watch the doc directly.
    pub(super) fn add_subagent_surface(
        &mut self,
        chat_id: String,
        doc_id: String,
        title: String,
        frozen: bool,
        cx: &mut Context<Self>,
    ) {
        // The chip lives in the conversation column — the pane it opens into
        // may still be closed.
        if !self.right_pane_open(cx) {
            self.toggle_right_pane(cx);
        }
        if let Some((&id, _)) = self
            .subagent_tabs
            .iter()
            .find(|(_, tab)| tab.doc_id == doc_id)
        {
            self.set_right_active(RightSurface::Subagent(id), cx);
            return;
        }
        self.subagent_seq += 1;
        let id = self.subagent_seq;
        // A live subagent follows its streaming end (main-transcript feel);
        // a frozen one reads top-down.
        let transcript =
            cx.new(|cx| Transcript::for_doc(self.state.clone(), doc_id.clone(), !frozen, cx));
        let events = cx.subscribe(&transcript, Self::on_transcript_event);
        let fetch = if frozen {
            self.spawn_subagent_snapshot_fetch(&chat_id, &doc_id, cx)
        } else {
            self.state
                .update(cx, |s, cx| s.watch_subagent_doc(doc_id.clone(), cx));
            None
        };
        self.subagent_tabs.insert(
            id,
            SubagentTab {
                chat_id,
                doc_id,
                title: title.into(),
                transcript,
                _fetch: fetch,
                _events: events,
            },
        );
        let key = self.panel_key(cx);
        self.right_tabs
            .entry(key)
            .or_default()
            .push(RightSurface::Subagent(id));
        self.set_right_active(RightSurface::Subagent(id), cx);
    }

    /// Fetch a finished subagent's frozen transcript blob
    /// (`{chat_id}/{doc_id}`); on ANY failure fall back to watching the doc
    /// — the blob upload is best-effort engine-side.
    pub(super) fn spawn_subagent_snapshot_fetch(
        &self,
        chat_id: &str,
        doc_id: &str,
        cx: &mut Context<Self>,
    ) -> Option<Task<()>> {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.state
                .update(cx, |s, cx| s.watch_subagent_doc(doc_id.to_string(), cx));
            return None;
        };
        let blob_ref = format!("{chat_id}/{doc_id}");
        let state = self.state.clone();
        let doc_id = doc_id.to_string();
        Some(cx.spawn(async move |_, cx| {
            let reply = crate::attachments::call_with_timeout(
                &engine,
                cx.background_executor(),
                methods::FETCH_TOOL_BLOB,
                serde_json::json!({ "blobRef": blob_ref }),
                Duration::from_secs(20),
            )
            .await;
            let entries: Option<Vec<holt_doc::SessionMessageEntry>> = reply.ok().and_then(|v| {
                let text = v.get("text")?.as_str()?.to_owned();
                serde_json::from_str(&text).ok()
            });
            state.update(cx, |s, cx| {
                match entries {
                    Some(entries) => s.set_subagent_snapshot(doc_id, entries),
                    None => s.watch_subagent_doc(doc_id, cx),
                }
                cx.notify();
            });
        }))
    }

    /// A surface tab's ✕. The active fallback happens naturally through
    /// [`Self::resolved_right_active`] on the next frame.
    pub(super) fn close_right_surface(
        &mut self,
        surface: RightSurface,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Retire uses the tab's recorded session, not the one on screen, and
        // does not need a window. The rest of this function only clears the
        // current session.
        if let RightSurface::ProcessLog(id) = surface {
            self.retire_process_log(id, cx);
            return;
        }
        if let RightSurface::Terminal(tab) = surface {
            let panel = self.right_terminal_panel(cx);
            panel.update(cx, |panel, cx| panel.close_tab_by_key(tab, window, cx));
            return;
        }
        let key = self.panel_key(cx);
        if let Some(tabs) = self.right_tabs.get_mut(&key) {
            tabs.retain(|s| *s != surface);
        }
        match surface {
            RightSurface::File(id) => {
                // Space-owned, and a modified tab stops for its
                // Save/Discard/Cancel decision first (decision 11).
                self.request_close_file(id, window, cx);
            }
            RightSurface::Diff(id) => {
                // Dropping the entity tears down its diff watch.
                self.diffs.remove(&id);
                self.diff_subs.remove(&id);
                // The canonical registration dies with its tab, so the next
                // Chat Controls click opens a fresh tab instead of re-aiming
                // a dead id.
                self.worktree_diff_tabs
                    .retain(|_, registered| *registered != id);
            }
            RightSurface::Git(id) => {
                self.git_panels.remove(&id);
                self.git_subs.remove(&id);
            }
            RightSurface::TurnReview(id) => {
                self.turn_reviews.remove(&id);
                if self.turn_review_id == Some(id) {
                    self.turn_review_id = None;
                }
            }
            RightSurface::Terminal(tab) => {
                let panel = self.right_terminal_panel(cx);
                panel.update(cx, |panel, cx| panel.close_tab_by_key(tab, window, cx));
            }
            RightSurface::Subagent(id) => {
                // Unwatch drops the watch task — that cancels the engine-side
                // watch and unpins the subagent doc from the engine LRU. A
                // task tab still in its unbound stage shows the same doc's
                // rows, so the feed outlives this tab when one is open.
                if let Some(tab) = self.subagent_tabs.remove(&id) {
                    let doc_id = tab.doc_id;
                    if !self.doc_feed_needed(&doc_id, cx) {
                        self.state
                            .update(cx, |s, _| s.unwatch_subagent_doc(&doc_id));
                    }
                }
            }
            RightSurface::Task(id) => {
                // Close releases this tab's subscriptions alone: the
                // message view dies with the tab, the document feed only
                // when nothing else shows the doc. Never a command — a
                // close is not a stop (REQ-02: 关闭标签不停止任务).
                if let Some(tab) = self.task_tabs.remove(&id) {
                    let (doc_id, chat_id, task_id) = {
                        let tab = tab.read(cx);
                        (
                            tab.origin.doc_id().map(str::to_owned),
                            tab.chat_id.clone(),
                            tab.task_id.clone(),
                        )
                    };
                    self.task_tab_subs.remove(&id);
                    if let Some(task_id) = task_id {
                        self.state
                            .update(cx, |s, _| s.unwatch_task_view(&chat_id, &task_id));
                    }
                    // A continued record's document feed goes only when
                    // nothing else shows it; a side-chat draft has none.
                    if let Some(doc_id) = doc_id
                        && !self.doc_feed_needed(&doc_id, cx)
                    {
                        self.state
                            .update(cx, |s, _| s.unwatch_subagent_doc(&doc_id));
                    }
                }
            }
            // Handled before `panel_key`: this arm keeps the match exhaustive.
            RightSurface::ProcessLog(_) => {}
            RightSurface::ContextUsage => {
                // No tab owns the report anymore; dropping its observer also
                // stops snapshot comparisons while the surface is closed.
                self.context_usage = None;
            }
            RightSurface::Files | RightSurface::Picker => {}
        }
        self.panels.update(&key, |p| {
            if p.right_active == surface {
                p.right_active = RightSurface::Picker;
            }
        });
        self.collapse_right_pane_if_empty(cx);
    }

    /// A close that leaves the pane with no surface tab closes the pane with
    /// it: an open pane with nothing to show is the picker's to fill only when
    /// the user opened it on purpose, never the residue of a closed tab (user
    /// request — closing the last tab closed the pane).
    pub(super) fn collapse_right_pane_if_empty(&mut self, cx: &mut Context<Self>) {
        if !self.right_surface_rows(cx).is_empty() {
            return;
        }
        let key = self.panel_key(cx);
        self.panels.update(&key, |p| {
            p.changes_open = false;
            p.right_active = RightSurface::Picker;
        });
        cx.notify();
    }

    /// Open (or focus) the read-only log for one background process.
    ///
    /// The pane opens before the dedup check. A log that was already opened,
    /// then hidden by closing the pane, has to come back on the next click
    /// instead of returning while the pane stays shut.
    pub(super) fn open_process_log(
        &mut self,
        status: &holt_rpc::background::BackgroundProcessStatus,
        cx: &mut Context<Self>,
    ) {
        if !self.right_pane_open(cx) {
            self.toggle_right_pane(cx);
        }
        if let Some(&id) = self
            .process_logs
            .iter()
            .find(|(_, tab)| tab.process_id == status.process_id)
            .map(|(id, _)| id)
        {
            let key = self
                .process_logs
                .get(&id)
                .expect("just found")
                .panel_key
                .clone();
            let surface = RightSurface::ProcessLog(id);
            let tabs = self.right_tabs.entry(key).or_default();
            if !tabs.contains(&surface) {
                tabs.push(surface);
            }
            self.set_right_active(surface, cx);
            return;
        }
        self.process_log_seq += 1;
        let id = self.process_log_seq;
        let view = cx.new(|cx| {
            crate::terminal::log::ProcessLogPane::new(
                self.state.clone(),
                status.process_id.clone(),
                cx,
            )
        });
        let observe = cx.observe(&view, |_, _, cx| cx.notify());
        let title: SharedString = status
            .name
            .clone()
            .unwrap_or_else(|| status.command.clone())
            .into();
        let key = self.panel_key(cx);
        self.process_logs.insert(
            id,
            ProcessLogTab {
                process_id: status.process_id.clone(),
                panel_key: key.clone(),
                title,
                command: status.command.clone(),
                started_at: status.started_at,
                _observe: observe,
                view,
            },
        );
        self.right_tabs
            .entry(key)
            .or_default()
            .push(RightSurface::ProcessLog(id));
        self.set_right_active(RightSurface::ProcessLog(id), cx);
    }

    /// Drop one log tab and take it off the session that opened it.
    pub(super) fn retire_process_log(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(tab) = self.process_logs.remove(&id) else {
            return;
        };
        let key = tab.panel_key;
        if let Some(tabs) = self.right_tabs.get_mut(&key) {
            tabs.retain(|surface| *surface != RightSurface::ProcessLog(id));
        }
        self.panels.update(&key, |panels| {
            if panels.right_active == RightSurface::ProcessLog(id) {
                panels.right_active = RightSurface::Picker;
            }
        });
        cx.notify();
        // Only the strip on screen can have lost its last tab; a log retired
        // in another session leaves that session's pane alone.
        if key == self.panel_key(cx) {
            self.collapse_right_pane_if_empty(cx);
        }
    }

    /// A process row that left the standing list takes its log with it,
    /// whichever session is on screen.
    pub(super) fn reconcile_process_logs(&mut self, cx: &mut Context<Self>) {
        let live: Vec<String> = self
            .state
            .read(cx)
            .background_processes
            .iter()
            .map(|row| row.process_id.clone())
            .collect();
        let stale: Vec<u64> = self
            .process_logs
            .iter()
            .filter(|(_, tab)| !live.iter().any(|id| id == &tab.process_id))
            .map(|(id, _)| *id)
            .collect();
        for id in stale {
            self.retire_process_log(id, cx);
        }
    }

    fn render_process_log(&mut self, id: u64, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let Some(tab) = self.process_logs.get(&id) else {
            return Empty.into_any_element();
        };
        let command = tab.command.clone();
        let started = process_log_clock(tab.started_at);
        let history_full = tab.view.read(cx).history_full();
        let view = tab.view.clone();
        let command_tip = command.clone();
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .debug_selector(|| "process-log-header".into())
                    .h(px(32.0))
                    .px(px(8.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .flex_none()
                    .child(
                        div()
                            .id("process-log-command")
                            .debug_selector(|| "process-log-command".into())
                            .min_w_0()
                            .flex_1()
                            .font_family(theme.font_mono.clone())
                            .text_size(crate::typography::ui_rems(12.0))
                            .text_color(theme.text)
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .truncate()
                            .tooltip(move |_, cx| {
                                cx.new(|_| crate::popover::TextTooltip(command_tip.clone().into()))
                                    .into()
                            })
                            .child(command),
                    )
                    .child(
                        div()
                            .debug_selector(|| "process-log-started".into())
                            .flex_none()
                            .text_size(crate::typography::ui_rems(11.0))
                            .text_color(theme.text_faint)
                            .child(t!("terminal_panel.log_started_at", time = started)),
                    )
                    .when(history_full, |row| {
                        row.child(
                            div()
                                .debug_selector(|| "process-log-capped".into())
                                .flex_none()
                                .text_size(crate::typography::ui_rems(11.0))
                                .text_color(theme.text_faint)
                                .child(t!("terminal_panel.log_history_capped").to_string()),
                        )
                    }),
            )
            .child(div().flex_1().min_h_0().child(view))
            .into_any_element()
    }

    /// Right pane — the surface host (t3code RightPanelTabs): hidden by
    /// default, drag-resizable. Content is the ACTIVE surface — the Diff
    /// page (its options row + the lazy [`Changes`] viewer), an embedded
    /// terminal, or the surface picker when no tabs exist.
    pub(super) fn render_right_pane(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::of(cx).clone();
        let bg = theme.bg;
        let content: AnyElement = if self.right_pane_open(cx) {
            match self.resolved_right_active(cx) {
                RightSurface::Diff(id) if self.diffs.contains_key(&id) => {
                    let changes = self.diffs.get(&id).cloned().expect("checked");
                    // Idempotent — also covers a persisted-open pane on boot.
                    changes.update(cx, |changes, cx| changes.ensure_content(cx));
                    // The diff options (scope dropdown, ref selector,
                    // fold-all) moved DOWN from the titlebar band — the
                    // surface tabs own that row now; the expand/close
                    // buttons stayed up there (user request).
                    let controls =
                        changes.update(cx, |changes, cx| changes.render_header_controls(cx));
                    div()
                        .size_full()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .flex_none()
                                .h(px(36.0))
                                .px(px(8.0))
                                .border_b_1()
                                .border_color(theme.border)
                                .child(controls),
                        )
                        .child(div().flex_1().min_h_0().child(changes))
                        .into_any_element()
                }
                RightSurface::File(id) => match self.file_space_key(cx).and_then(|space| {
                    self.file_state
                        .space(&space)
                        .and_then(|tabs| tabs.find(id))
                        .map(|tab| {
                            (
                                tab.viewer.clone(),
                                tab.title().to_string(),
                                tab.path.clone(),
                            )
                        })
                }) {
                    None => Empty.into_any_element(),
                    Some((viewer, title, path)) => {
                        let title: SharedString = title.into();
                        let path: SharedString = path.into();
                        // The Markdown mode control (ticket 08), when this
                        // tab offers one — same convention as the Diff
                        // surface's header controls row.
                        let mode_controls =
                            viewer.update(cx, |viewer, cx| viewer.render_header_controls(cx));
                        // The collapsed tree column's way back (spec decision
                        // 2, independent collapse): the column's own hide
                        // control leaves with it, so the editor header hosts
                        // the same tree icon while it is hidden.
                        let tree_reveal = (!self.file_tree_visible).then(|| {
                            div()
                                .id("reveal-file-tree")
                                .flex_none()
                                .size(px(20.0))
                                .rounded(px(5.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .hover(|style| style.bg(crate::theme::ink(0.09)))
                                .tooltip(|_, cx| {
                                    cx.new(|_| {
                                        crate::popover::TextTooltip(
                                            t!("terminal_panel.surface.show_file_sidebar").into(),
                                        )
                                    })
                                    .into()
                                })
                                .on_click(cx.listener(|this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.set_file_tree_visible(true, cx);
                                    this.focus_file_tree(window, cx);
                                }))
                                .child(
                                    icon(crate::icons::TREE_SIDEBAR)
                                        .size(px(12.0))
                                        .text_color(theme.text_muted.opacity(0.8)),
                                )
                        });
                        // The file surface's own 36px header row: the entry name
                        // with its full path as the muted companion (diff-surface
                        // convention). The body renders the read-only viewer.
                        div()
                            .size_full()
                            .flex()
                            .flex_row()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .h_full()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .id("file-viewer-header")
                                            .flex_none()
                                            .h(px(36.0))
                                            .px(px(8.0))
                                            .border_b_1()
                                            .border_color(theme.border)
                                            .flex()
                                            .items_center()
                                            .gap(px(6.0))
                                            .overflow_hidden()
                                            .child(
                                                div()
                                                    .flex_none()
                                                    .text_size(crate::typography::ui_rems(11.5))
                                                    .font_weight(gpui::FontWeight::MEDIUM)
                                                    .text_color(theme.text)
                                                    .truncate()
                                                    .child(title),
                                            )
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .flex_1()
                                                    .truncate()
                                                    .text_size(crate::typography::ui_rems(10.5))
                                                    .text_color(theme.text_muted.opacity(0.7))
                                                    .child(path),
                                            )
                                            .children(mode_controls)
                                            .children(tree_reveal),
                                    )
                                    .child(div().flex_1().min_h_0().child(viewer)),
                            )
                            .child(self.render_file_tree_pane(cx))
                            .into_any_element()
                    }
                },
                // File browsing shares this host with Git and Terminal.
                RightSurface::Files => self.render_file_tree_surface(cx),
                RightSurface::ContextUsage => self.context_usage_panel(cx).into_any_element(),
                // The Git panel owns its whole surface (header included).
                RightSurface::Git(id) if self.git_panels.contains_key(&id) => self
                    .git_panels
                    .get(&id)
                    .expect("checked")
                    .clone()
                    .into_any_element(),
                // The Turn review: the File surface's header convention —
                // the fixed "Review" title with the aimed path as the muted
                // companion — over the read-only body.
                RightSurface::TurnReview(id) if self.turn_reviews.contains_key(&id) => {
                    let review = self.turn_reviews.get(&id).expect("checked").clone();
                    let path = review.update(cx, |review, _| review.header_path());
                    div()
                        .size_full()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .id("turn-review-header")
                                .flex_none()
                                .h(px(36.0))
                                .px(px(8.0))
                                .border_b_1()
                                .border_color(theme.border)
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .overflow_hidden()
                                .child(
                                    div()
                                        .flex_none()
                                        .text_size(crate::typography::ui_rems(11.5))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .child(t!("terminal_panel.surface.review")),
                                )
                                .child(
                                    div()
                                        .min_w_0()
                                        .flex_1()
                                        .truncate()
                                        .font_family(theme.font_mono.clone())
                                        .text_size(crate::typography::ui_rems(10.5))
                                        .text_color(theme.text_muted.opacity(0.7))
                                        .child(path),
                                ),
                        )
                        .child(div().flex_1().min_h_0().child(review))
                        .into_any_element()
                }
                RightSurface::Terminal(tab) => {
                    let panel = self.right_terminal_panel(cx);
                    // Keep the embedded panel's own active tab aligned with
                    // the resolved surface (fallbacks can move it).
                    let resize_suspended = self.tween_active(self.right_tween);
                    panel.update(cx, |panel, cx| {
                        panel.set_resize_suspended(resize_suspended);
                        panel.select_tab_by_key(tab, cx);
                    });
                    panel.into_any_element()
                }
                RightSurface::Subagent(id) if self.subagent_tabs.contains_key(&id) => {
                    let transcript = self
                        .subagent_tabs
                        .get(&id)
                        .expect("checked")
                        .transcript
                        .clone();
                    // The pane hosts its own jump pill: the conversation
                    // overlay's is bound to the PRIMARY transcript, and this
                    // one anchors to the pane (no composer stack to clear).
                    let pill = transcript.read(cx).jump_button_shown().then(|| {
                        div()
                            .absolute()
                            .bottom(px(16.0))
                            .left_0()
                            .right_0()
                            .flex()
                            .justify_center()
                            .child(self.jump_pill(
                                "subagent-jump-to-bottom",
                                "subagent-jump-pill",
                                transcript.clone(),
                                cx,
                            ))
                    });
                    // The engine-verified continue entry (task 12): only
                    // records the engine offers get one — ineligible
                    // records keep the plain read-only tab.
                    let continue_entry = self.render_subagent_continue_entry(id, cx);
                    // Read-only surface: the transcript fills the pane — no
                    // composer, no status strip.
                    div()
                        .size_full()
                        .relative()
                        .flex()
                        .flex_col()
                        .child(div().flex_1().min_h_0().child(transcript))
                        .children(pill)
                        .children(continue_entry)
                        .into_any_element()
                }
                RightSurface::Task(id) if self.task_tabs.contains_key(&id) => {
                    let tab = self.task_tabs.get(&id).expect("checked").clone();
                    let transcript = tab.read(cx).transcript();
                    // The same pane-anchored jump pill the Subagent tab
                    // carries (no composer stack to clear).
                    let pill = transcript.read(cx).jump_button_shown().then(|| {
                        div()
                            .absolute()
                            .bottom(px(16.0))
                            .left_0()
                            .right_0()
                            .flex()
                            .justify_center()
                            .child(self.jump_pill(
                                "task-jump-to-bottom",
                                "task-jump-pill",
                                transcript.clone(),
                                cx,
                            ))
                    });
                    // The conversation: the merged transcript (the legacy
                    // child's finished document as the read-only prefix,
                    // then the task's own turns) over the tab's own
                    // footer — status, input, stop, and continue. The
                    // input, focus, and commands belong to the TAB; the
                    // main chat's composer is untouched.
                    div()
                        .size_full()
                        .relative()
                        .flex()
                        .flex_col()
                        .child(div().flex_1().min_h_0().child(transcript))
                        .children(pill)
                        .child(tab)
                        .into_any_element()
                }
                RightSurface::ProcessLog(id) => self.render_process_log(id, &theme, cx),
                _ => self.render_surface_picker(cx),
            }
        } else {
            gpui::Empty.into_any_element()
        };
        let content = if self.right_pane_open(cx) {
            // The tab strip mounts only once a surface exists: with zero tabs
            // (the picker) it was an empty 36px band whose bottom hairline
            // floated between the titlebar and the cards — a severed look.
            let has_tabs = !self.right_surface_rows(cx).is_empty();
            div()
                .size_full()
                .flex()
                .flex_col()
                .when(has_tabs, |el| {
                    el.child(
                        div()
                            .id("right-surface-tabs-row")
                            .flex_none()
                            .h(px(36.0))
                            .px(px(8.0))
                            .border_b_1()
                            .border_color(theme.border)
                            .flex()
                            .items_center()
                            .child(self.render_right_tab_strip(cx)),
                    )
                })
                .child(div().flex_1().min_h_0().child(content))
                .into_any_element()
        } else {
            content
        };
        // Flush panel (user request — the inset card is gone): full window
        // height with a left hairline. On glass the panel paints no fill of
        // its own — it sits straight on the root's frost, so the blurred
        // desktop reads through exactly as strongly as through the sidebar
        // column (a translucent fill stacked here flattened that glass —
        // user report); opaque platforms keep the true tone. The resize
        // grabber lives outside this clipped container, on the root layout's
        // seam.
        let panel = div()
            .size_full()
            .flex()
            .flex_col()
            // In takeover the panel's left edge IS the sidebar seam, which
            // already carries the sidebar tone's right hairline — a second
            // border there doubled up (user report).
            .when(!self.right_pane_expanded, |el| {
                el.border_l_1().border_color(theme.border)
            })
            .when(!theme.is_glass(), |el| el.bg(bg))
            .overflow_hidden()
            // The titlebar is a glass overlay over the full-height content
            // row on macOS/Linux; the panel's own chrome starts below it.
            // Windows draws a dedicated strip in normal flow instead.
            .pt(px(Theme::chrome_top_inset()))
            .child(content);
        let target = self.right_target(cx);
        self.right_pane_container(
            self.right_tween,
            target,
            div().h_full().relative().child(panel).into_any_element(),
        )
    }

    /// The right pane's empty state: a compact vertical list of surface rows
    /// (icon + label). The old two-card grid clipped in narrow panes and
    /// wasted short ones.
    pub(super) fn render_surface_picker(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::of(cx).clone();
        let text = theme.text;
        let muted = theme.text_muted;
        let border = theme.border;
        let border_strong = theme.border_strong;
        let row = |id: &'static str, icon_path: &'static str, title: Cow<'static, str>| {
            div()
                .id(id)
                .w_full()
                .h(px(44.0))
                .px(px(14.0))
                .rounded(px(10.0))
                .border_1()
                .border_color(border)
                .bg(crate::theme::ink(0.02))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .cursor_pointer()
                .hover(move |s| s.bg(crate::theme::ink(0.05)).border_color(border_strong))
                .child(icon(icon_path).size(px(15.0)).flex_none().text_color(muted))
                .child(
                    div()
                        .text_size(crate::typography::ui_rems(13.0))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(text)
                        .child(SharedString::from(title)),
                )
        };
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .p(px(16.0))
            .child(
                div()
                    .w_full()
                    .max_w(px(280.0))
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    // File first — the tree + file tabs are the browsing
                    // surface (ticket 11), a peer of Terminal and Git. It
                    // needs a workspace: the no-project empty state offers
                    // terminals only.
                    .when(self.file_space_key(cx).is_some(), |el| {
                        el.child(
                            row(
                                "surface-card-file",
                                icons::DOCUMENT,
                                t!("terminal_panel.surface.file"),
                            )
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    if this.add_file_surface(cx) {
                                        this.focus_file_tree(window, cx);
                                    }
                                },
                            )),
                        )
                    })
                    .child(
                        row(
                            "surface-card-terminal",
                            icons::TERMINAL,
                            t!("terminal_panel.surface.terminal"),
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.add_terminal_surface(cx);
                        })),
                    )
                    // Git only where there IS git — the pane itself no
                    // longer gates on it (terminals work anywhere). The card
                    // opens the Git panel's commit graph (ticket 03); the
                    // diff viewer keeps its own Diff row in the `+` menu.
                    .when(self.space_git_detected(cx), |el| {
                        el.child(
                            row(
                                "surface-card-git",
                                icons::GIT_BRANCH,
                                t!("terminal_panel.surface.git"),
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.add_git_surface(cx);
                            })),
                        )
                    }),
            )
            .into_any_element()
    }

    pub(super) fn close_right_plus(&mut self, cx: &mut Context<Self>) {
        if self.right_plus.begin_close() {
            popover::reap_popup(cx, |shell: &mut Self| &mut shell.right_plus);
        }
        cx.notify();
    }

    /// The titlebar strip over the right pane: one chip per surface tab
    /// (icon · title · ✕) plus the `+` menu — the t3code RightPanelTabs bar,
    /// living in the top row; the diff options moved into the pane below.
    pub(crate) fn render_right_tab_strip(&mut self, cx: &mut Context<Self>) -> AnyElement {
        /// Fixed chip slot — the terminal drawer's drag mechanics (drop-index
        /// quantisation + slide offsets) assume uniform widths.
        const CHIP_W: f32 = 112.0;
        const CHIP_SLOT: f32 = CHIP_W + 4.0; // + the strip's own gap

        let theme = Theme::of(cx).clone();
        // Heal drag state if the pointer was released outside the strip.
        if self.right_tab_drag.is_some() && !cx.has_active_drag() {
            self.right_tab_drag = None;
        }
        let rows = self.right_surface_rows(cx);
        let count = rows.len();
        let active = self.resolved_right_active(cx);
        let drag = self
            .right_tab_drag
            .as_ref()
            .map(|d| (d.from, d.over, d.epoch, d.prev_over));

        // Painted edge gradients use the previous frame's scroll state.
        const FADE_WIDTH: f32 = 36.0;
        let scrolled = -f32::from(self.right_tab_scroll.offset().x);
        let max_scroll = f32::from(self.right_tab_scroll.max_offset().x);
        let fade_left = scrolled > 1.0;
        let fade_right = scrolled < max_scroll - 1.0;
        // The old session-tab strip's proven scroll shape: the flex row IS
        // the scroller (id + overflow_x_scroll + track_scroll), wrapped in a
        // relative min_w_0 region below; drop math runs in CONTENT
        // coordinates (viewport-relative x plus the scrolled-off width).
        let scroll_for_drag = self.right_tab_scroll.clone();
        let mut strip = div()
            .id("right-surface-strip")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .min_w_0()
            .overflow_x_scroll()
            .track_scroll(&self.right_tab_scroll)
            .on_drag_move::<RightTabDrag>(cx.listener(
                move |this, event: &gpui::DragMoveEvent<RightTabDrag>, _, cx| {
                    let payload = event.drag(cx);
                    if !this.strip_drag_key_matches(&payload.panel_key, cx) {
                        return;
                    }
                    let from = payload.from;
                    let rel_x = f32::from(event.event.position.x)
                        - f32::from(event.bounds.left())
                        - f32::from(scroll_for_drag.offset().x);
                    let over = crate::terminal::panel::drop_index(rel_x, CHIP_SLOT, count);
                    this.update_right_tab_drag_over(from, over, cx);
                },
            ))
            .on_drop::<RightTabDrag>(cx.listener(move |this, payload: &RightTabDrag, _, cx| {
                if !this.strip_drag_key_matches(&payload.panel_key, cx) {
                    this.right_tab_drag = None;
                    cx.notify();
                    return;
                }
                let to = this
                    .right_tab_drag
                    .as_ref()
                    .map(|d| d.over)
                    .unwrap_or(payload.from);
                this.right_tab_drag = None;
                this.reorder_right_tabs(payload.from, to, cx);
            }));
        for (ix, (surface, title)) in rows.into_iter().enumerate() {
            let is_active = surface == active;
            let icon_path = match surface {
                RightSurface::Diff(_) => icons::GIT_BRANCH,
                RightSurface::Git(_) => icons::CHECKLIST,
                RightSurface::Subagent(_) => icons::BOT,
                RightSurface::Task(_) => icons::CHAT_ROUND_LINE,
                RightSurface::File(_) => icons::DOCUMENT,
                RightSurface::TurnReview(_) => icons::EYE,
                RightSurface::ContextUsage => icons::CHART_COLUMN,
                _ => icons::TERMINAL,
            };
            // A live subagent tab swaps its icon for the mini working
            // spinner (the history fetch button's in-flight recipe) — the
            // doc's streaming tail entry IS the run's liveness, so the swap
            // settles by itself when the subagent finishes.
            let subagent_running = match surface {
                RightSurface::Subagent(id) => self.subagent_tabs.get(&id).is_some_and(|tab| {
                    self.state
                        .read(cx)
                        .sub_transcript(&tab.doc_id)
                        .last()
                        .is_some_and(|e| e.status == Some(holt_doc::MessageStatus::Streaming))
                }),
                _ => false,
            };
            // A modified file tab carries a dot beside its title (decision 7).
            let file_dirty = match surface {
                RightSurface::File(id) => self
                    .file_space_key(cx)
                    .and_then(|space| self.file_state.space(&space).and_then(|tabs| tabs.find(id)))
                    .is_some_and(|tab| tab.viewer.read(cx).is_dirty()),
                _ => false,
            };
            // Reserve a trailing close slot so hover never shifts the title.
            let group: SharedString = format!("right-surface-tab-{ix}").into();
            let ghost_title = title.clone();
            let chip = div()
                .id(("right-surface-tab", ix))
                .group(group.clone())
                .h(px(24.0))
                .w(px(CHIP_W))
                .flex_none()
                .pl(px(4.0))
                .pr(px(8.0))
                .rounded(px(6.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(3.0))
                .cursor_pointer()
                // The old session-tab strip's solved carve-out: NOT
                // `.occlude()` — a BlockMouse hitbox ends the hit test,
                // so the scroll container behind the tabs never saw
                // wheel events and an overflowing strip could not be
                // scrolled (tabs tile the whole region). ExceptScroll
                // keeps the titlebar drag-region carve-out and lets the
                // strip scroll.
                .block_mouse_except_scroll()
                .on_mouse_down(gpui::MouseButton::Left, |_, window, _| {
                    window.prevent_default()
                })
                .when(is_active, |el| el.bg(crate::theme::wash(0.10)))
                .when(!is_active, |el| {
                    el.hover(|s| s.bg(crate::theme::wash(0.06)))
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.set_right_active(surface, cx);
                }))
                // Middle-click closes, like every tab strip.
                .on_mouse_down(
                    gpui::MouseButton::Middle,
                    cx.listener(move |this, _, window, cx| {
                        this.close_right_surface(surface, window, cx);
                    }),
                )
                .on_drag(
                    RightTabDrag {
                        panel_key: match surface {
                            // File tabs belong to the Space: the drag stays
                            // valid across Chat switches mid-gesture.
                            RightSurface::File(_) => self
                                .file_space_key(cx)
                                .map(|space| format!("file-space:{space}"))
                                .unwrap_or_else(|| self.panel_key(cx)),
                            _ => self.panel_key(cx),
                        },
                        from: ix,
                        title: ghost_title,
                    },
                    |payload, _point, _, cx| {
                        let title = payload.title.clone();
                        cx.stop_propagation();
                        cx.new(|_| SurfaceTabGhost { title })
                    },
                )
                .child(
                    div()
                        .flex_none()
                        .size(px(18.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(if subagent_running {
                            loaders::mini_glyph_spinner(
                                format!("subagent-tab-{ix}"),
                                2.0,
                                theme.glyph,
                                cx.entity_id(),
                                cx,
                            )
                            .into_any_element()
                        } else {
                            icon(icon_path)
                                .size(px(12.0))
                                .text_color(if is_active {
                                    theme.text_muted
                                } else {
                                    theme.text_muted.opacity(0.7)
                                })
                                .into_any_element()
                        }),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(crate::typography::ui_rems(11.5))
                        .text_color(if is_active {
                            theme.text
                        } else {
                            theme.text_muted
                        })
                        .child(title),
                )
                .when(file_dirty, |el| {
                    el.child(
                        div()
                            .flex_none()
                            .size(px(5.0))
                            .rounded_full()
                            .bg(theme.accent),
                    )
                })
                .child(
                    div()
                        .id(("right-surface-close", ix))
                        .flex_none()
                        .size(px(18.0))
                        .rounded(px(4.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .opacity(0.0)
                        .group_hover(group.clone(), |s| s.opacity(1.0))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.close_right_surface(surface, window, cx);
                        }))
                        .child(
                            icon(icons::CLOSE)
                                .size(px(12.0))
                                .text_color(theme.text_muted),
                        ),
                );
            // Sliding transform while a sibling drags over (the terminal
            // drawer's exact recipe): animate 150ms between committed
            // offsets; the dragged tab leaves an invisible spacer — the
            // ghost carries it.
            let wrapped: AnyElement = match drag {
                Some((from, over, epoch, prev_over)) if ix != from => {
                    let target = crate::terminal::panel::slide_offset(ix, from, over) * CHIP_SLOT;
                    let start =
                        crate::terminal::panel::slide_offset(ix, from, prev_over) * CHIP_SLOT;
                    div()
                        .relative()
                        .child(chip.with_animation(
                            ("right-tab-slide", (ix as u64) | ((epoch as u64) << 32)),
                            TAB_SLIDE.animation(),
                            move |el, t| el.left(px(motion::lerp(start, target, t))),
                        ))
                        .into_any_element()
                }
                Some((from, ..)) if ix == from => div()
                    .w(px(CHIP_W))
                    .h(px(24.0))
                    .flex_none()
                    .into_any_element(),
                _ => chip.into_any_element(),
            };
            strip = strip.child(wrapped);
        }
        // The `+` — a small menu offering the three surfaces (t3 "Add panel
        // surface"); mirrors the picker cards.
        let plus_open = self.right_plus.get().is_some();
        let plus_fade = "right-surface-add-fade";
        let mut plus = div()
            .id("right-surface-add")
            .size(px(24.0))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(6.0))
            .cursor_pointer()
            .bg(motion::hover_blend(
                plus_fade,
                crate::theme::wash(0.0),
                crate::theme::wash(0.11),
            ))
            .on_hover(motion::hover_listener(plus_fade))
            .block_mouse_except_scroll()
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|this, _, window, _| {
                    window.prevent_default();
                    this.right_plus.note_trigger_press();
                }),
            )
            .on_click(cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                if this.right_plus.take_press_was_open() {
                    this.close_right_plus(cx);
                } else {
                    this.right_plus.open(());
                    cx.notify();
                }
            }))
            .child(
                icon(icons::PLUS)
                    .size(px(13.0))
                    .text_color(theme.text_muted),
            );
        if plus_open {
            let closing = self.right_plus.closing_since();
            let menu = popover::popover_card(&theme)
                .w(px(168.0))
                .on_mouse_down_out(cx.listener(|this, _, _, cx| this.close_right_plus(cx)))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        // File needs a workspace (same gate as the picker);
                        // the no-project empty state is terminals only.
                        .when(self.file_space_key(cx).is_some(), |menu| {
                            menu.child(
                                popover::menu_row(&theme, false, "right-plus-file")
                                    .id("right-plus-file-row")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        if this.add_file_surface(cx) {
                                            this.focus_file_tree(window, cx);
                                        }
                                        this.close_right_plus(cx);
                                    }))
                                    .child(
                                        icon(icons::DOCUMENT)
                                            .size(px(13.0))
                                            .text_color(theme.text_muted),
                                    )
                                    .child(SharedString::from(t!("terminal_panel.surface.file"))),
                            )
                        })
                        .child(
                            popover::menu_row(&theme, false, "right-plus-terminal")
                                .id("right-plus-terminal-row")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.add_terminal_surface(cx);
                                    this.close_right_plus(cx);
                                }))
                                .child(
                                    icon(icons::TERMINAL)
                                        .size(px(13.0))
                                        .text_color(theme.text_muted),
                                )
                                .child(SharedString::from(t!("terminal_panel.surface.terminal"))),
                        )
                        .when(self.space_git_detected(cx), |menu| {
                            menu.child(
                                popover::menu_row(&theme, false, "right-plus-git")
                                    .id("right-plus-git-row")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.add_git_surface(cx);
                                        this.close_right_plus(cx);
                                    }))
                                    .child(
                                        icon(icons::CHECKLIST)
                                            .size(px(13.0))
                                            .text_color(theme.text_muted),
                                    )
                                    // The Git panel's Status tab (ticket 03).
                                    .child(SharedString::from(t!("terminal_panel.surface.git"))),
                            )
                            // The Changes diff viewer keeps its own entry
                            // here — the picker's Git card moved to the
                            // panel (ticket 03).
                            .child(
                                popover::menu_row(&theme, false, "right-plus-diff")
                                    .id("right-plus-diff-row")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.add_diff_surface(cx);
                                        this.close_right_plus(cx);
                                    }))
                                    .child(
                                        icon(icons::GIT_BRANCH)
                                            .size(px(13.0))
                                            .text_color(theme.text_muted),
                                    )
                                    .child(SharedString::from(t!("terminal_panel.surface.diff"))),
                            )
                        }),
                )
                .into_any_element();
            plus = plus.relative().child(popover::anchored_menu_below_gap(
                "right-plus-menu",
                menu,
                closing,
                10.0,
            ));
        }
        // The empty-state picker already offers every surface. Show a single
        // Chrome-style add-tab affordance only after at least one tab exists.
        strip = strip.when(count > 0, |strip| strip.child(plus));
        // Non-glass themes paint edge gradients on whichever side hides tabs;
        // glass themes render the region without a fade.
        let glass = theme.is_glass();
        let bar_bg = theme.surface;
        let region = div()
            .relative()
            .min_w_0()
            .size_full()
            .flex()
            .items_center()
            .child(strip)
            .when(fade_left && !glass, |el| {
                el.child(
                    div()
                        .absolute()
                        .left_0()
                        .top_0()
                        .bottom_0()
                        .w(px(FADE_WIDTH))
                        .bg(gpui::linear_gradient(
                            90.0,
                            gpui::linear_color_stop(bar_bg, 0.0),
                            gpui::linear_color_stop(bar_bg.opacity(0.0), 1.0),
                        )),
                )
            })
            .when(fade_right && !glass, |el| {
                el.child(
                    div()
                        .absolute()
                        .right_0()
                        .top_0()
                        .bottom_0()
                        .w(px(FADE_WIDTH))
                        .bg(gpui::linear_gradient(
                            270.0,
                            gpui::linear_color_stop(bar_bg, 0.0),
                            gpui::linear_color_stop(bar_bg.opacity(0.0), 1.0),
                        )),
                )
            });
        region.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use holt_proto::{
        RewindConflict, RewindConflictReason, RewindReply, TurnRestoreFile, TurnRestoreOutcome,
        TurnRestoreRefusal, TurnRestoreReply, UndoWriter,
    };
    use holt_rpc::{RpcError, RpcReply, RpcService, memory_client};
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use tokio::sync::oneshot;

    type RewindReceiver = oneshot::Receiver<RewindReply>;

    type RestoreReceiver = oneshot::Receiver<TurnRestoreReply>;

    struct RewindEngine {
        plans: Mutex<VecDeque<RewindReceiver>>,
        confirms: Mutex<VecDeque<RewindReceiver>>,
        restores: Mutex<VecDeque<RestoreReceiver>>,
        plan_calls: Mutex<Vec<serde_json::Value>>,
        confirm_calls: Mutex<Vec<serde_json::Value>>,
        restore_calls: Mutex<Vec<serde_json::Value>>,
    }

    impl RewindEngine {
        fn new(plans: Vec<RewindReceiver>, confirms: Vec<RewindReceiver>) -> Self {
            Self::with_restores(plans, confirms, Vec::new())
        }

        fn with_restores(
            plans: Vec<RewindReceiver>,
            confirms: Vec<RewindReceiver>,
            restores: Vec<RestoreReceiver>,
        ) -> Self {
            Self {
                plans: Mutex::new(plans.into()),
                confirms: Mutex::new(confirms.into()),
                restores: Mutex::new(restores.into()),
                plan_calls: Mutex::new(Vec::new()),
                confirm_calls: Mutex::new(Vec::new()),
                restore_calls: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl RpcService for RewindEngine {
        async fn handle(
            &self,
            method: &str,
            params: serde_json::Value,
        ) -> Result<RpcReply, RpcError> {
            let receiver = match method {
                holt_rpc::methods::REWIND_TO_MESSAGE => {
                    self.plan_calls.lock().unwrap().push(params);
                    self.plans.lock().unwrap().pop_front()
                }
                holt_rpc::methods::CONFIRM_REWIND => {
                    self.confirm_calls.lock().unwrap().push(params);
                    self.confirms.lock().unwrap().pop_front()
                }
                holt_rpc::methods::RESTORE_TURN_CHANGES => {
                    self.restore_calls.lock().unwrap().push(params);
                    let receiver = self
                        .restores
                        .lock()
                        .unwrap()
                        .pop_front()
                        .expect("a scripted reply for every restore call");
                    let reply = receiver.await.map_err(|_| RpcError::Closed)?;
                    return RpcReply::value(&reply);
                }
                _ => return Err(RpcError::UnknownMethod(method.into())),
            }
            .expect("a scripted reply for every rewind call");
            let reply = receiver.await.map_err(|_| RpcError::Closed)?;
            RpcReply::value(&reply)
        }
    }

    struct RewindHarness<'a> {
        shell: Entity<Shell>,
        state: Entity<AppState>,
        visual: &'a mut gpui::VisualTestContext,
        engine: Arc<RewindEngine>,
        runtime: tokio::runtime::Runtime,
    }

    impl RewindHarness<'_> {
        fn pump(&mut self) {
            for _ in 0..12 {
                self.runtime
                    .block_on(async { tokio::task::yield_now().await });
                self.visual.run_until_parked();
            }
        }

        fn plan(&mut self, message_id: &str, text: &str) {
            self.shell.update(&mut *self.visual, |shell, cx| {
                shell.plan_rewind("chat-1".into(), message_id.into(), text.into(), cx)
            });
            self.pump();
        }

        fn select(&mut self, chat_id: &str) {
            self.state.update(&mut *self.visual, |state, cx| {
                state.select_chat(Some(chat_id.into()), cx)
            });
            self.pump();
        }

        fn click_confirm(&mut self) {
            let bounds = self
                .visual
                .debug_bounds("rewind-confirm")
                .expect("the clean plan renders its confirm button");
            self.visual
                .simulate_click(bounds.center(), Default::default());
            self.pump();
        }

        /// Ask for the whole Turn's restore, the way the Turn card does.
        fn restore(&mut self, message_id: &str) {
            self.shell.update(&mut *self.visual, |shell, cx| {
                shell.restore_turn_changes("chat-1".into(), message_id.into(), cx)
            });
            self.pump();
        }

        /// The card's restore mark.
        fn mark(&self, message_id: &str) -> Option<crate::state::TurnRestoreMark> {
            self.visual
                .read(|cx| self.state.read(cx).turn_restores.get(message_id).cloned())
        }

        /// The newest notice's kind and text.
        fn last_notice(&self) -> Option<(HoltNoticeKind, String)> {
            self.visual.read(|cx| {
                self.shell
                    .read(cx)
                    .holt_notices
                    .last()
                    .map(|notice| (notice.kind, notice.message.to_string()))
            })
        }

        fn dialog(&self) -> Option<(String, String, String)> {
            self.visual.read(|cx| {
                self.shell.read(cx).rewind_confirm.as_ref().map(|confirm| {
                    (
                        confirm.chat_id.clone(),
                        confirm.plan.plan_id.clone(),
                        confirm.message_text.clone(),
                    )
                })
            })
        }
    }

    fn rewind_harness<'a>(
        cx: &'a mut gpui::TestAppContext,
        engine: Arc<RewindEngine>,
    ) -> RewindHarness<'a> {
        cx.update(|cx| cx.set_global(Theme::default()));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let state = cx.new(|_| {
            let mut state = AppState::new();
            for id in ["chat-1", "chat-2"] {
                state.chats.push(
                    serde_json::from_value(serde_json::json!({
                        "id": id, "deviceId": "test-device", "archived": false,
                        "cwd": "/tmp", "createdAt": "2026-11-01T00:00:00Z"
                    }))
                    .unwrap(),
                );
            }
            state.selected_chat = Some("chat-1".into());
            state
        });
        let client = {
            let _enter = runtime.enter();
            memory_client(engine.clone())
        };
        state.update(cx, |state, cx| state.attach_test_engine(client, cx));
        let (shell, visual) = cx.add_window_view(|_, cx| {
            let mut shell = Shell::new(
                state.clone(),
                EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            );
            shell.debug_gate = Some(GatePhase::Ready);
            shell.route = Route::Chat;
            shell.active_chat = "chat-1".into();
            shell
        });
        let mut harness = RewindHarness {
            shell,
            state,
            visual,
            engine,
            runtime,
        };
        harness.pump();
        harness
    }

    fn clean_plan(plan_id: &str) -> RewindReply {
        RewindReply {
            plan_id: plan_id.into(),
            turns: 1,
            steps: 0,
            will_stop_turn: false,
            pending_count: 0,
            workflows_to_stop: Vec::new(),
            running_processes: 0,
            files: Vec::new(),
            conflicts: Vec::new(),
            applied: false,
        }
    }

    #[gpui::test]
    fn rewind_plan_replies_only_open_the_latest_current_chat_interaction(
        cx: &mut gpui::TestAppContext,
    ) {
        let (old_tx, old_rx) = oneshot::channel();
        let (new_tx, new_rx) = oneshot::channel();
        let (cross_tx, cross_rx) = oneshot::channel();
        let engine = Arc::new(RewindEngine::new(
            vec![old_rx, new_rx, cross_rx],
            Vec::new(),
        ));
        let mut harness = rewind_harness(cx, engine);

        harness.plan("message-old", "old text");
        harness.plan("message-new", "new text");
        assert_eq!(harness.engine.plan_calls.lock().unwrap().len(), 2);

        // The newer RPC settles first. The older reply arriving afterwards
        // must not replace its dialog.
        new_tx.send(clean_plan("plan-new")).unwrap();
        harness.pump();
        assert_eq!(
            harness.dialog(),
            Some(("chat-1".into(), "plan-new".into(), "new text".into()))
        );
        old_tx.send(clean_plan("plan-old")).unwrap();
        harness.pump();
        assert_eq!(
            harness.dialog(),
            Some(("chat-1".into(), "plan-new".into(), "new text".into()))
        );

        // A chat switch both closes the visible dialog and invalidates a plan
        // still in flight. Its late reply cannot reopen over the destination.
        harness.select("chat-2");
        assert_eq!(harness.dialog(), None);
        harness.select("chat-1");
        harness.plan("message-cross", "cross text");
        harness.select("chat-2");
        cross_tx.send(clean_plan("plan-cross")).unwrap();
        harness.pump();
        assert_eq!(harness.dialog(), None);
        assert!(harness.visual.debug_bounds("rewind-confirm").is_none());
    }

    /// Dynamic-orchestration task 20: a plan another executor's writes
    /// block opens the dialog naming each file and who changed it — a task
    /// by its title, the editor as itself — and offers nothing to confirm:
    /// no button renders and no ConfirmRewind leaves.
    #[gpui::test]
    fn orchestration_restore_a_blocked_plan_names_the_task_and_the_file(
        cx: &mut gpui::TestAppContext,
    ) {
        let _locale = crate::i18n::tests::locale_lock();
        let (plan_tx, plan_rx) = oneshot::channel();
        let engine = Arc::new(RewindEngine::new(vec![plan_rx], Vec::new()));
        let mut harness = rewind_harness(cx, engine);

        harness.plan("message-1", "restore me");
        plan_tx
            .send(RewindReply {
                conflicts: vec![
                    RewindConflict {
                        path: "a.txt".into(),
                        reason: RewindConflictReason::Changed,
                        by: Some(UndoWriter::Task {
                            task_id: "task-9".into(),
                            title: Some("Fix the login form".into()),
                        }),
                    },
                    RewindConflict {
                        path: "b.txt".into(),
                        reason: RewindConflictReason::MixedWrites,
                        by: Some(UndoWriter::Editor),
                    },
                ],
                ..clean_plan("plan-1")
            })
            .unwrap();
        harness.pump();

        let (_, plan_id, _) = harness.dialog().expect("the blocked plan opens the dialog");
        assert_eq!(plan_id, "plan-1");
        // What the dialog renders for the staged plan — the render's own
        // derivation of the body, and whether it offers a confirm.
        let plan = harness.visual.read(|cx| {
            harness
                .shell
                .read(cx)
                .rewind_confirm
                .as_ref()
                .map(|confirm| confirm.plan.clone())
                .expect("the plan is staged")
        });
        let (_, body, can_confirm) = crate::rewind::rewind_question(&plan);
        assert!(!can_confirm);
        let task = t!(
            "changes_git.restore.undo_writer.task",
            title = "Fix the login form"
        );
        let moved = t!(
            "conversation_transcript.rewind.conflict_changed_by",
            writer = task.as_ref()
        );
        let editor = t!("changes_git.restore.undo_writer.editor");
        let mixed = t!(
            "conversation_transcript.rewind.conflict_mixed",
            writer = editor.as_ref()
        );
        assert!(
            body.contains(
                t!(
                    "conversation_transcript.rewind.conflict_line",
                    path = "a.txt",
                    reason = moved.as_ref()
                )
                .as_ref()
            ),
            "{body}"
        );
        assert!(
            body.contains(
                t!(
                    "conversation_transcript.rewind.conflict_line",
                    path = "b.txt",
                    reason = mixed.as_ref()
                )
                .as_ref()
            ),
            "{body}"
        );
        // Nothing to confirm.
        assert!(harness.visual.debug_bounds("rewind-confirm").is_none());
        assert!(harness.engine.confirm_calls.lock().unwrap().is_empty());
    }

    /// Dynamic-orchestration task 20: a restore the engine refused for a
    /// file another executor wrote inside the Turn reports it on the card
    /// — who wrote the file, the other file restored, the card marked
    /// failed-with-refusals — and the request is the whole Turn's.
    #[gpui::test]
    fn orchestration_restore_a_mixed_file_is_reported_with_its_writer(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::state::TurnRestoreMark;

        let _locale = crate::i18n::tests::locale_lock();
        let (restore_tx, restore_rx) = oneshot::channel();
        let engine = Arc::new(RewindEngine::with_restores(
            Vec::new(),
            Vec::new(),
            vec![restore_rx],
        ));
        let mut harness = rewind_harness(cx, engine);

        harness.restore("message-1");
        assert_eq!(
            harness.engine.restore_calls.lock().unwrap().as_slice(),
            &[serde_json::json!({
                "chatId": "chat-1", "messageId": "message-1", "paths": []
            })]
        );
        assert_eq!(harness.mark("message-1"), Some(TurnRestoreMark::Running));

        restore_tx
            .send(TurnRestoreReply {
                files: vec![
                    TurnRestoreFile {
                        path: "a.txt".into(),
                        outcome: TurnRestoreOutcome::Refused {
                            reason: TurnRestoreRefusal::MixedWrites {
                                by: UndoWriter::Task {
                                    task_id: "task-9".into(),
                                    title: Some("Fix the login form".into()),
                                },
                            },
                        },
                        by: None,
                    },
                    TurnRestoreFile {
                        path: "b.txt".into(),
                        outcome: TurnRestoreOutcome::Refused {
                            reason: TurnRestoreRefusal::Conflict,
                        },
                        by: Some(UndoWriter::Chat {
                            chat_id: "chat-2".into(),
                            title: None,
                        }),
                    },
                ],
                overlaps: Vec::new(),
            })
            .unwrap();
        harness.pump();

        assert_eq!(harness.mark("message-1"), Some(TurnRestoreMark::Failed));
        let (kind, notice) = harness.last_notice().expect("the outcome is reported");
        assert!(kind == HoltNoticeKind::Warning);
        let task = t!(
            "changes_git.restore.undo_writer.task",
            title = "Fix the login form"
        );
        let mixed = t!("changes_git.restore.refusal.mixed", writer = task.as_ref());
        assert!(
            notice.contains(
                t!(
                    "changes_git.restore.summary.refused_line",
                    path = "a.txt",
                    reason = mixed.as_ref()
                )
                .as_ref()
            ),
            "{notice}"
        );
        let other = t!("changes_git.restore.undo_writer.chat_untitled");
        let moved = t!(
            "changes_git.restore.refusal.by",
            reason = t!("changes_git.restore.refusal.conflict").as_ref(),
            writer = other.as_ref()
        );
        assert!(
            notice.contains(
                t!(
                    "changes_git.restore.summary.refused_line",
                    path = "b.txt",
                    reason = moved.as_ref()
                )
                .as_ref()
            ),
            "{notice}"
        );
    }

    #[gpui::test]
    fn rewind_confirm_sends_its_plan_id_and_drops_a_cross_chat_conflict(
        cx: &mut gpui::TestAppContext,
    ) {
        let (plan_tx, plan_rx) = oneshot::channel();
        let (confirm_tx, confirm_rx) = oneshot::channel();
        let engine = Arc::new(RewindEngine::new(vec![plan_rx], vec![confirm_rx]));
        let mut harness = rewind_harness(cx, engine);

        harness.plan("message-1", "restore me");
        plan_tx.send(clean_plan("the-current-plan")).unwrap();
        harness.pump();
        harness.click_confirm();
        assert_eq!(
            harness.engine.confirm_calls.lock().unwrap().as_slice(),
            &[serde_json::json!({"chatId": "chat-1", "planId": "the-current-plan"})]
        );

        harness.select("chat-2");
        confirm_tx
            .send(RewindReply {
                conflicts: vec![RewindConflict {
                    path: "moved.txt".into(),
                    reason: RewindConflictReason::Changed,
                    by: None,
                }],
                ..clean_plan("the-current-plan")
            })
            .unwrap();
        harness.pump();
        assert_eq!(harness.dialog(), None);
        assert!(harness.visual.debug_bounds("rewind-cancel").is_none());
    }

    #[test]
    fn right_pane_ceiling_preserves_the_chat_floor() {
        assert_eq!(right_pane_max_width(1200.0, 256.0), 644.0);
        assert_eq!(1200.0 - 256.0 - 644.0, CHAT_PANEL_MIN);
        // The chat floor wins over the right pane's preferred 360px minimum
        // when the whole window is unusually narrow.
        assert_eq!(right_pane_max_width(800.0, 256.0), 244.0);
        assert_eq!(800.0 - 256.0 - 244.0, CHAT_PANEL_MIN);
    }

    #[test]
    fn right_pane_takeover_consumes_the_chat_column() {
        assert_eq!(right_pane_takeover_width(1200.0, 256.0), 944.0);
        assert_eq!(1200.0 - 256.0 - 944.0, 0.0);
    }

    // ---- per-session panel flags (§1.10/1.11 parity: holt sessionPanels) ----

    #[test]
    fn session_panels_default_closed_per_chat() {
        let panels = SessionPanels::default();
        assert_eq!(panels.get("a"), ChatPanels::default());
        // Everything closed until explicitly opened (user request — the
        // brief default-open popped the pane on every visited session).
        assert!(!panels.get("a").terminal_open);
        assert!(!panels.get("a").changes_open);
        assert_eq!(panels.get("a").right_active, RightSurface::Picker);
        // The new-chat canvas ("" key) is its own session, also closed.
        assert!(!panels.get("").terminal_open);
    }

    #[test]
    fn session_panels_flags_are_chat_scoped() {
        let mut panels = SessionPanels::default();
        // Opening the terminal in chat A opens it ONLY in chat A.
        assert!(panels.toggle_terminal("a"));
        assert!(panels.get("a").terminal_open);
        assert!(!panels.get("b").terminal_open);
        assert!(!panels.get("").terminal_open);
        // Changes pane in B is independent of A's terminal.
        assert!(panels.toggle_changes("b"));
        assert!(panels.get("b").changes_open);
        assert!(!panels.get("b").terminal_open);
        assert!(!panels.get("a").changes_open);
        // Switching back to A restores A's state untouched.
        assert!(panels.get("a").terminal_open);
        // Toggling off round-trips.
        assert!(!panels.toggle_terminal("a"));
        assert!(!panels.get("a").terminal_open);
    }

    #[test]
    fn session_panels_both_flags_coexist_per_chat() {
        let mut panels = SessionPanels::default();
        panels.toggle_terminal("a");
        panels.toggle_changes("a");
        assert_eq!(
            panels.get("a"),
            ChatPanels {
                terminal_open: true,
                changes_open: true,
                ..Default::default()
            }
        );
        assert_eq!(panels.get("b"), ChatPanels::default());
        // The right pane round-trips back closed.
        assert!(!panels.toggle_changes("a"));
        assert!(!panels.get("a").changes_open);
    }

    #[test]
    fn session_panels_update_tracks_right_surfaces() {
        let mut panels = SessionPanels::default();
        panels.update("a", |p| p.right_active = RightSurface::Diff(3));
        assert_eq!(panels.get("a").right_active, RightSurface::Diff(3));
        // Other chats keep the picker default.
        assert_eq!(panels.get("b").right_active, RightSurface::Picker);
        panels.update("a", |p| p.right_active = RightSurface::Terminal(7));
        assert_eq!(panels.get("a").right_active, RightSurface::Terminal(7));
    }
}
