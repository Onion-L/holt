//! The Chat Controls Changes section: the selected chat's checkout as one
//! named state — not-git, loading, folder unavailable, watch failed, clean
//! or dirty — with the live branch line and working-tree totals, and the
//! single entry it offers, the canonical working-tree Diff tab.
//!
//! The section owns the panel's `WatchCheckoutDiffs` subscription
//! ([`Shell::ensure_chat_controls_watch`] /
//! [`Shell::stop_chat_controls_watch`]) but not when it runs: the parent
//! entry [`Shell::render_chat_controls`] decides by route, visibility, chat
//! and Git space, and calls stop on every early return. Background process
//! watching is not here — it belongs to `AppState` and outlives the panel.

use holt_proto::CheckoutDiff;

use super::*;
use crate::changes::{apply_diff_frame, resolve_diff};
use crate::shell::right_pane::RightSurface;

/// The Changes section's horizontal padding — how far its row sits from the
/// panel edge — and the row's own, either side of its content. The title
/// sits [`CHANGES_TITLE_INDENT`] further in than the row.
const CHANGES_SECTION_PADDING: f32 = 10.0;
const CHANGES_ROW_PADDING: f32 = 8.0;
const CHANGES_TITLE_INDENT: f32 = 7.0;
/// The Changes row on one line: its height, and the line box inside it. The
/// padding above and below the box is half their difference.
const CHANGES_ROW_HEIGHT: f32 = 28.0;
const CHANGES_ROW_LINE_HEIGHT: f32 = 18.0;

/// The Changes summary's explicit state. Nothing unknown ever reads as
/// "clean": no frame, a failed subscription, a non-Git folder, or an
/// inaccessible directory is a named state of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ChangesSummary {
    /// The chat's space row says the folder is not a repository — nothing
    /// to watch, no clickable entry.
    NotGit,
    /// Subscribed but the opening snapshot has not landed yet — or the
    /// chat's space row itself has not arrived from the watch (a git chat
    /// must not flash "not a repository" during startup).
    Loading,
    /// The opening snapshot arrived without this chat's checkout: the
    /// watcher skips checkouts it cannot read (`git_watch.rs` snapshot_all),
    /// so an inaccessible folder or one outside every watched git root
    /// lands here — never clean, never clickable.
    Unwatched,
    /// The subscription failed to start or ended mid-stream (it retries on
    /// the sync cadence while the panel stays visible).
    WatchFailed,
    /// A resolved frame with no patch and no files.
    Clean,
    Dirty {
        files: usize,
        additions: u32,
        deletions: u32,
        truncated: bool,
    },
}

/// The chat's space-row `git_detected` — `None` while the row itself has
/// not arrived from the watch (a git chat must not read as non-Git then).
pub(super) fn chat_space_git(chat: &Chat, state: &crate::state::AppState) -> Option<bool> {
    chat.space_id
        .as_deref()
        .and_then(|space_id| state.space_row(space_id))
        .map(|space| space.git_detected)
}

/// The name the Changes row leads with: the project's, spelled exactly as
/// the sidebar spells it ([`holt_proto::Space::display_name`]) — `None`
/// only while the space row itself has not arrived.
fn chat_space_name(chat: &Chat, state: &crate::state::AppState) -> Option<String> {
    chat.space_id
        .as_deref()
        .and_then(|space_id| state.space_row(space_id))
        .map(|space| space.display_name().to_string())
}

/// The summary state for one render: pure, so the boundaries stay
/// unit-testable. `space_git` is `Some(false)` for a non-Git space row,
/// `None` while the row itself is still loading.
fn changes_summary(
    space_git: Option<bool>,
    snapshot_seen: bool,
    watch_failed: Option<&str>,
    resolved: Option<&CheckoutDiff>,
) -> ChangesSummary {
    match space_git {
        Some(false) => ChangesSummary::NotGit,
        _ if watch_failed.is_some() => ChangesSummary::WatchFailed,
        None => ChangesSummary::Loading,
        Some(true) => match resolved {
            None if !snapshot_seen => ChangesSummary::Loading,
            None => ChangesSummary::Unwatched,
            // Same clean judgment as the pane's diff_phase: an empty patch
            // AND no files.
            Some(diff) if diff.patch.trim().is_empty() && diff.files.is_empty() => {
                ChangesSummary::Clean
            }
            Some(diff) => ChangesSummary::Dirty {
                files: diff.files.len(),
                additions: diff.additions,
                deletions: diff.deletions,
                truncated: diff.truncated,
            },
        },
    }
}

/// The branch line under the section title, independent of Clean/Dirty: the
/// live branch name; "Detached · short sha" when HEAD carries no branch; and
/// nothing for an unborn repo (both fields `None` — never a fabricated
/// branch). The short sha is the same 7-char convention as the commit tab
/// title. Pure.
fn changes_branch_label(diff: &CheckoutDiff) -> Option<Cow<'static, str>> {
    if let Some(branch) = diff.branch.as_deref() {
        return Some(Cow::Owned(branch.to_string()));
    }
    diff.head_sha.as_deref().map(|sha| {
        let short: String = sha.chars().take(7).collect();
        Cow::Owned(t!("chat_controls.changes_detached", sha = short).into_owned())
    })
}

/// The Changes row's text after the icon: the project's name, then `·` and
/// the branch. The name alone when HEAD names nothing (an unborn
/// repository), the branch alone before the name is in. Pure.
fn changes_identity_label(name: Option<&str>, branch: Option<&str>) -> Option<SharedString> {
    match (name, branch) {
        (Some(name), Some(branch)) => Some(format!("{name} · {branch}").into()),
        (Some(name), None) => Some(name.to_string().into()),
        (None, branch) => branch.map(SharedString::from),
    }
}

/// The Changes row's shape: the one every state of the summary renders in,
/// so a status giving way to the entry moves nothing but the content. An
/// 18px line box with 5px above and below is a 28px row; a status long
/// enough to wrap grows the row instead of clipping. At rest it has no
/// plate — the entry's active and hover states bring that.
fn changes_row() -> gpui::Div {
    div()
        .w_full()
        .min_h(px(CHANGES_ROW_HEIGHT))
        .flex()
        .flex_row()
        .items_center()
        .px(px(CHANGES_ROW_PADDING))
        .py(px((CHANGES_ROW_HEIGHT - CHANGES_ROW_LINE_HEIGHT) / 2.0))
        .rounded(px(Theme::CONTROL_RADIUS))
        .line_height(px(CHANGES_ROW_LINE_HEIGHT))
}

/// The Changes row's line totals — `+22,000` and `-10,767` — grouped by
/// thousands: a number a person reads in full. Pure.
fn changes_stat_text(additions: u32, deletions: u32) -> (String, String) {
    (
        format!("+{}", crate::token_display::thousands(u64::from(additions))),
        format!("-{}", crate::token_display::thousands(u64::from(deletions))),
    )
}

impl Shell {
    /// The read-only Changes section: the selected chat's live
    /// branch and working-tree line totals, read straight off the frames the
    /// summary's own `WatchCheckoutDiffs` subscription folds — the patch
    /// text is never parsed (it runs to megabytes; the counts are fields).
    /// A title, then one row: the branch icon, `project · branch`, and the
    /// totals at the right end. Strictly read-only: no branch switching or staging —
    /// the Composer picker owns those. The only affordance is the Clean/Dirty
    /// row itself, which aims the panel's canonical working-tree diff tab;
    /// its plate is that row's active state — the pane showing that tab —
    /// and its hover, never its resting look. The other states render a
    /// named status in the same row shape and no entry at all, so no click
    /// can create a forever-Preparing diff and Loading → Dirty moves nothing
    /// but the content.
    pub(super) fn chat_controls_changes_section(
        &mut self,
        chat: &Chat,
        space_git: Option<bool>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let resolved = resolve_diff(&self.chat_controls_changes, chat);
        let summary = changes_summary(
            space_git,
            self.chat_controls_snapshot_seen,
            self.chat_controls_watch_failed.as_deref(),
            resolved,
        );
        let branch = resolved
            .and_then(changes_branch_label)
            .map(SharedString::from);
        let name = {
            let state = self.state.read(cx);
            chat_space_name(chat, state)
        };
        let label = changes_identity_label(name.as_deref(), branch.as_deref());
        // A clean tree keeps both totals, at zero: the row holds its shape
        // and the eye its landmarks.
        let stats = match summary {
            ChangesSummary::Clean => Some((0, 0, false)),
            ChangesSummary::Dirty {
                additions,
                deletions,
                truncated,
                ..
            } => Some((additions, deletions, truncated)),
            _ => None,
        };
        let watch_error = self.chat_controls_watch_failed.clone();
        let mut section = div()
            .debug_selector(|| "chat-controls-changes-section".into())
            .w_full()
            .px(px(CHANGES_SECTION_PADDING))
            .pt(px(11.0))
            .pb(px(8.0))
            .flex()
            .flex_col()
            .gap(px(7.0))
            .child(
                // The branch icon lives in the row, so the title stands
                // alone, a label rather than a headline.
                div()
                    .pl(px(CHANGES_TITLE_INDENT))
                    .text_size(crate::typography::ui_rems(13.0))
                    .text_color(theme.text_muted)
                    .child(t!("chat_controls.changes")),
            );
        match summary {
            // The two states that may open the working-tree diff. The whole
            // row is the entry: clean opens the existing (empty) diff too.
            ChangesSummary::Clean | ChangesSummary::Dirty { .. } => {
                let tooltip: SharedString = t!("changes_git.scope.working_tree").into();
                let mut identity = div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(14.0))
                    .child(
                        crate::icons::icon(crate::icons::GIT_BRANCH)
                            .size(px(15.0))
                            .flex_none()
                            .text_color(theme.text),
                    );
                // An unborn repo (no branch, no HEAD sha) still names its
                // project rather than a fabricated branch. A long label
                // truncates — it never widens the panel.
                if let Some(label) = label {
                    identity = identity.child(
                        div()
                            .debug_selector(|| "chat-controls-changes-branch".into())
                            .min_w_0()
                            .truncate()
                            .text_size(crate::typography::ui_rems(13.0))
                            .text_color(theme.text)
                            .child(label),
                    );
                }
                let active = self.chat_controls_changes_active(cx);
                let mut row = changes_row()
                    .id("chat-controls-changes-open")
                    .debug_selector(|| "chat-controls-changes-open".into())
                    .gap(px(8.0))
                    .cursor_pointer()
                    .when(active, |el| el.bg(crate::theme::ink(0.06)))
                    .hover(move |el| el.bg(crate::theme::ink(if active { 0.10 } else { 0.06 })))
                    .tooltip(move |_, cx| {
                        cx.new(|_| crate::popover::TextTooltip(tooltip.clone()))
                            .into()
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_chat_controls_changes(cx);
                    }))
                    .child(identity);
                if let Some((additions, deletions, truncated)) = stats {
                    let (added, removed) = changes_stat_text(additions, deletions);
                    // A zero total is the quiet tint whatever the others say.
                    let tint = |value: u32, colour: gpui::Hsla| {
                        if value == 0 { theme.text_faint } else { colour }
                    };
                    let counts = div()
                        .debug_selector(|| "chat-controls-changes-stats".into())
                        .flex_none()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .text_size(crate::typography::ui_rems(13.0))
                        .child(
                            div()
                                .debug_selector(|| "chat-controls-changes-additions".into())
                                .flex_none()
                                .text_color(tint(additions, theme.diff_add))
                                .child(SharedString::from(added)),
                        )
                        .child(
                            div()
                                .debug_selector(|| "chat-controls-changes-deletions".into())
                                .flex_none()
                                .text_color(tint(deletions, theme.diff_del))
                                .child(SharedString::from(removed)),
                        );
                    row = row.child(counts);
                    if truncated {
                        row = row.child(
                            div()
                                .debug_selector(|| "chat-controls-changes-truncated".into())
                                .flex_none()
                                .text_size(crate::typography::ui_rems(10.0))
                                .px(px(6.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(theme.warning.opacity(0.08))
                                .text_color(theme.warning.opacity(0.75))
                                .child(t!("chat_controls.changes_truncated")),
                        );
                    }
                }
                section = section.child(row);
            }
            // Every other state is a named status with NO clickable entry:
            // a non-Git folder, an inaccessible one, a pending
            // snapshot, and a failed subscription are all distinct from a
            // clean tree.
            ChangesSummary::NotGit | ChangesSummary::Loading | ChangesSummary::Unwatched => {
                let label = match summary {
                    ChangesSummary::NotGit => t!("chat_controls.changes_not_git"),
                    ChangesSummary::Loading => t!("chat_controls.changes_loading"),
                    _ => t!("chat_controls.changes_unavailable"),
                };
                section = section.child(
                    changes_row()
                        .debug_selector(|| "chat-controls-changes-status".into())
                        .text_size(crate::typography::ui_rems(12.0))
                        .text_color(theme.text_faint)
                        .child(label),
                );
            }
            ChangesSummary::WatchFailed => {
                let error = watch_error.unwrap_or_default();
                section = section.child(
                    changes_row()
                        .debug_selector(|| "chat-controls-changes-status".into())
                        .min_w_0()
                        .line_clamp(3)
                        .text_size(crate::typography::ui_rems(12.0))
                        .text_color(theme.text_faint)
                        .child(t!("chat_controls.changes_watch_failed", error = error)),
                );
            }
        }
        section.into_any_element()
    }

    /// Arm the Changes summary's `WatchCheckoutDiffs` subscription
    /// (idempotent on the live task). Only the visible render path calls
    /// this, and only for a git-detected chat — the engine's shared watcher
    /// stops with its last subscriber, so a hidden panel runs no background
    /// capture. Failures retry on the flat 2 s cadence the Changes pane
    /// uses, flagging [`ChangesSummary::WatchFailed`] meanwhile. A Chat
    /// switch does NOT restart the subscription: frames are addressed by
    /// checkout id and re-resolved per selected chat.
    pub(super) fn ensure_chat_controls_watch(&mut self, cx: &mut Context<Self>) {
        if self.chat_controls_watch.is_some() {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            // Engine still booting — retry on the next render.
            return;
        };
        self.chat_controls_watch = Some(cx.spawn(async move |this, cx| {
            loop {
                let detail: String = match engine
                    .client()
                    .subscribe(methods::WATCH_CHECKOUT_DIFFS, serde_json::json!({}))
                    .await
                {
                    Ok(mut rx) => {
                        // The stream's first frame is always the opening
                        // list snapshot: past it, a missing frame for this
                        // chat's checkout means Unwatched, not Loading.
                        let mut first_frame = true;
                        while let Some(value) = rx.recv().await {
                            let alive = this.update(cx, |this, cx| {
                                this.chat_controls_watch_failed = None;
                                // An opening list folds nothing when it is
                                // empty — and that is exactly the case that
                                // settles Loading into Unwatched — so the
                                // first frame always re-renders.
                                let opening = std::mem::take(&mut first_frame);
                                if opening {
                                    this.chat_controls_snapshot_seen = true;
                                }
                                let folded =
                                    apply_diff_frame(&mut this.chat_controls_changes, value);
                                if opening || folded {
                                    cx.notify();
                                }
                            });
                            if alive.is_err() {
                                return;
                            }
                        }
                        // Stream ended (engine restart / reconnect): the
                        // interrupted phrase names it in the banner.
                        t!("changes_git.watch.interrupted").into_owned()
                    }
                    Err(err) => err.to_string(),
                };
                let alive = this.update(cx, |this, cx| {
                    this.chat_controls_watch_failed = Some(detail);
                    cx.notify();
                });
                if alive.is_err() {
                    return;
                }
                cx.background_executor().timer(Duration::from_secs(2)).await;
            }
        }));
    }

    /// Whether the Changes row is active: the right pane is open and its
    /// showing surface is the canonical working-tree diff this row opens —
    /// the Titlebar trigger's rule one level down, following what is
    /// visible rather than the click that made it so. Closing the tab or
    /// walking to another surface clears it with no bookkeeping of its own.
    fn chat_controls_changes_active(&self, cx: &App) -> bool {
        self.right_pane_open(cx)
            && matches!(
                self.resolved_right_active(cx),
                RightSurface::Diff(id)
                    if self.worktree_diff_tabs.get(&self.panel_key(cx)) == Some(&id)
            )
    }

    /// Drop the summary subscription and its folded frames. Called on every
    /// early exit of the visible path (route, panel visibility, no chat,
    /// non-Git space). No `cx.notify()` here: the caller's render already
    /// drives this frame, and a notify from inside render would loop.
    pub(super) fn stop_chat_controls_watch(&mut self) {
        if self.chat_controls_watch.take().is_none()
            && self.chat_controls_changes.is_empty()
            && !self.chat_controls_snapshot_seen
            && self.chat_controls_watch_failed.is_none()
        {
            return;
        }
        self.chat_controls_changes.clear();
        self.chat_controls_snapshot_seen = false;
        self.chat_controls_watch_failed = None;
    }
}

#[cfg(test)]
mod tests;
