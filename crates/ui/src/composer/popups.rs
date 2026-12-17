//! Completion popups: `@` file mentions and `/` slash commands — parallel
//! token-driven state machines (mutually exclusive by token shape) sharing one
//! floating-scrollbar treatment.

use super::Composer;

use std::borrow::Cow;
use std::ops::Range;

use gpui::{App, Context, SharedString, Window, div, prelude::*, px};

use holt_proto::{FileSearchMatch, ProviderId, SkillListing, SlashCommand};
use holt_rpc::{RpcError, methods};

use super::slash::{SlashCandidate, popup_candidates};
use crate::i18n::t;
use crate::theme::Theme;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MentionToken {
    range: Range<usize>,
    query: String,
}

/// The `@` must begin a token. This intentionally excludes `name@example.com`
/// and ordinary words while allowing punctuation such as `(@src`.
fn mention_token(text: &str, cursor: usize) -> Option<MentionToken> {
    if cursor > text.len() || !text.is_char_boundary(cursor) {
        return None;
    }
    let token_start = text[..cursor]
        .char_indices()
        .rev()
        .find_map(|(at, ch)| ch.is_whitespace().then_some(at + ch.len_utf8()))
        .unwrap_or(0);
    let relative_at = text[token_start..cursor].rfind('@')?;
    let at = token_start + relative_at;
    let valid_boundary = at == 0
        || text[..at]
            .chars()
            .next_back()
            .is_some_and(|ch| ch.is_whitespace() || matches!(ch, '(' | '[' | '{'));
    if text[at + 1..cursor].contains('@') || !valid_boundary {
        return None;
    }
    let end = text[cursor..]
        .char_indices()
        .find_map(|(at, ch)| ch.is_whitespace().then_some(cursor + at))
        .unwrap_or(text.len());
    Some(MentionToken {
        range: at..end,
        query: text[at + 1..cursor].to_string(),
    })
}

/// Restart a popup's row stack at the top (fresh open / query / result set).
fn reset_scroll_offset(scroll: &gpui::ScrollHandle) {
    scroll.set_offset(gpui::Point::new(px(0.0), px(0.0)));
}

/// The `/` must open the input: slash commands are whole-prompt prefixes
/// (`/compact`, `/goal ship it`), so only the first token triggers, and a
/// query containing another `/` (a typed path) never does. The token's
/// range ends at the CARET, not at the command word's end: text that
/// followed the `/` (a `/` typed ahead of existing prose) was never typed
/// as the command, survives the fill, and reads as the directive's extra
/// instructions (`/compact <kept text>`).
fn slash_token(text: &str, cursor: usize) -> Option<MentionToken> {
    if cursor > text.len() || !text.is_char_boundary(cursor) || !text.starts_with('/') {
        return None;
    }
    let end = text
        .char_indices()
        .find_map(|(at, ch)| ch.is_whitespace().then_some(at))
        .unwrap_or(text.len());
    // Cursor outside the command token (typing the argument): popup closed.
    if cursor == 0 || cursor > end {
        return None;
    }
    let query = &text[1..cursor];
    if query.contains('/') {
        return None;
    }
    Some(MentionToken {
        range: 0..cursor,
        query: query.to_string(),
    })
}
/// Slash-command completion state: like [`FileMentionState`] but the
/// candidate list is a mixed-source model — the provider's commands
/// (`ListCommands`, cached per provider) merged ahead of catalog skills
/// (`ListSkills`, fetched once per cwd, provider-agnostic) — filtered
/// locally per keystroke, no RPC/debounce/skeleton churn while typing.
#[derive(Debug, Clone, Default)]
pub(super) struct SlashState {
    pub(super) token: Option<MentionToken>,
    /// The merged rows for the current open: skills first, commands after.
    pub(super) candidates: Vec<SlashCandidate>,
    /// Indices into `candidates`, filter-ranked for the query.
    pub(super) filtered: Vec<usize>,
    pub(super) active: Option<usize>,
    /// Provider the command entries are for (the `slash_cache` key).
    provider: Option<ProviderId>,
    /// The last skills catalog, with the cwd it was fetched for.
    skills: SkillListing,
    skills_cwd: Option<String>,
    request: u64,
    skills_request: u64,
    loading: bool,
    skills_loading: bool,
    error: Option<SharedString>,
    dismissed: Option<(Range<usize>, String)>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct FileMentionState {
    pub(super) token: Option<MentionToken>,
    results: Vec<FileSearchMatch>,
    active: Option<usize>,
    request: u64,
    loading: bool,
    /// The root the in-flight search ran against, snapshotted with the
    /// request: results bind to their absolute target against THIS root even
    /// if the selected Space changes before acceptance (spec: bind at
    /// selection, never re-resolve against a new root).
    root: Option<std::path::PathBuf>,
    /// Why the last search failed, for the popup. A failure MUST NOT render
    /// as "No matching files": searches fail for reasons the user can act on
    /// (an engine too old for `SearchFiles`, or unreachable), and the empty
    /// state hid them (user report).
    error: Option<SharedString>,
    /// Full token text, not just the cursor-relative query: moving within a
    /// dismissed token keeps it closed, while any edit re-enables completion.
    dismissed: Option<(Range<usize>, String)>,
}

fn mention_response_is_current(state: &FileMentionState, request: u64) -> bool {
    state.request == request && state.token.is_some()
}

/// A failed command discovery, translated for the popup.
fn slash_error_message(err: &RpcError) -> SharedString {
    match err {
        RpcError::UnknownMethod(_) => t!("composer_input.slash_popup.commands_unsupported").into(),
        RpcError::Transport(_) | RpcError::Closed => {
            t!("composer_input.slash_popup.engine_unreachable").into()
        }
        RpcError::BadParams(_) | RpcError::Failed(_) | RpcError::Coded { .. } => {
            t!("composer_input.slash_popup.commands_failed").into()
        }
    }
}

/// A failed skill listing, translated for the popup.
fn skills_error_message(err: &RpcError) -> SharedString {
    match err {
        RpcError::UnknownMethod(_) => t!("composer_input.slash_popup.skills_unsupported").into(),
        RpcError::Transport(_) | RpcError::Closed => {
            t!("composer_input.slash_popup.engine_unreachable").into()
        }
        RpcError::BadParams(_) | RpcError::Failed(_) | RpcError::Coded { .. } => {
            t!("composer_input.slash_popup.skills_failed").into()
        }
    }
}

impl Composer {
    fn sync_mention_controls(&mut self, cx: &mut Context<Self>) {
        let open = self.mention.token.is_some() || self.slash.token.is_some();
        let has_selection = if self.slash.token.is_some() {
            self.slash.active.is_some()
        } else {
            self.mention.active.is_some()
        };
        self.input.update(cx, |input, cx| {
            input.set_mention_controls(open, has_selection, cx)
        });
    }

    /// Tear down the entire completion lifecycle. Advancing the generation is
    /// important even when the spawned task is dropped: an RPC response may
    /// already be queued for delivery on the UI executor.
    pub(super) fn reset_mention(
        &mut self,
        dismissed: Option<(Range<usize>, String)>,
        cx: &mut Context<Self>,
    ) {
        let request = self.mention.request.wrapping_add(1);
        self.mention_task = None;
        self.mention = FileMentionState {
            request,
            dismissed,
            ..FileMentionState::default()
        };
        self.sync_mention_controls(cx);
    }

    pub(super) fn on_input_edited(&mut self, cx: &mut Context<Self>) {
        if self.wizard.is_some() {
            if self.mention.token.is_some() || self.mention_task.is_some() {
                self.reset_mention(None, cx);
            }
            if self.slash.token.is_some() || self.slash_task.is_some() {
                self.reset_slash(None, cx);
            }
            return;
        }
        let (text, cursor) = {
            let input = self.input.read(cx);
            (input.text().to_string(), input.cursor_offset())
        };
        // The canvas's armed mode drafts (/plan, /provider — set by their
        // bare directives) live only while the directive text still stands
        // (issue #86): deleting it disarms the draft, so a later unrelated
        // send cannot enter the mode by surprise. A send consumes the draft
        // at arming, so this never clobbers an in-flight enter.
        if !matches!(
            super::slash::parse(&text),
            super::slash::Parsed::Plan { .. }
        ) && self.plan_mode_draft
        {
            self.plan_mode_draft = false;
        }
        if !matches!(
            super::slash::parse(&text),
            super::slash::Parsed::Provider { .. }
        ) && self.pickers.read(cx).provider_mode_draft
        {
            self.pickers.update(cx, |pickers, cx| {
                pickers.provider_mode_draft = false;
                cx.notify();
            });
        }
        self.update_slash(&text, cursor, cx);
        let token = mention_token(&text, cursor);
        let still_dismissed = token.as_ref().is_some_and(|token| {
            self.mention
                .dismissed
                .as_ref()
                .is_some_and(|(range, value)| {
                    token.range == *range && text.get(range.clone()) == Some(value.as_str())
                })
        });
        if still_dismissed {
            self.mention.token = None;
            self.mention_task = None;
            self.sync_mention_controls(cx);
            cx.notify();
            return;
        }
        self.mention.dismissed = None;
        if token == self.mention.token {
            self.sync_mention_controls(cx);
            cx.notify();
            return;
        }
        self.mention.request = self.mention.request.wrapping_add(1);
        self.mention_task = None;
        // Refining an open menu keeps the stale rows visible until the new
        // response lands — clearing here made the popup bounce through the
        // skeleton (and a different height) on every keystroke.
        let refining = self.mention.token.is_some() && token.is_some();
        self.mention.token = token.clone();
        if !refining {
            self.mention.results.clear();
            self.mention.active = None;
            // Fresh open: the row stack restarts at the top.
            reset_scroll_offset(&self.mention_scroll);
        }
        self.mention.error = None;
        self.mention.loading = token.is_some();
        self.sync_mention_controls(cx);
        let Some(token) = token else {
            cx.notify();
            return;
        };
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.mention.loading = false;
            cx.notify();
            return;
        };
        let selector = {
            let state = self.state.read(cx);
            state.search_selector()
        };
        if selector.is_none() {
            self.mention.loading = false;
            cx.notify();
            return;
        }
        // Snapshot the search root with the request — acceptance binds
        // results against this root, not against whatever is selected later.
        self.mention.root = self.mention_root(cx);
        let request = self.mention.request;
        let (chat_id, space_id) = selector.as_ref().map(|s| s.ids()).unwrap_or((None, None));
        let chat_id = chat_id.map(str::to_string);
        let space_id = space_id.map(str::to_string);
        self.mention_task = Some(cx.spawn(async move |this, cx| {
            // The shared `SearchFiles` round trip (debounce, call, one cold-
            // start retry, decode) — the same plumbing the ⌘P palette rides.
            let result = crate::attachments::search_files(
                &engine,
                cx.background_executor(),
                &token.query,
                chat_id.as_deref(),
                space_id.as_deref(),
            )
            .await;
            this.update(cx, |composer, cx| {
                if !mention_response_is_current(&composer.mention, request) {
                    return;
                }
                composer.mention.loading = false;
                match result {
                    Ok(results) => {
                        composer.mention.error = None;
                        composer.mention.active = (!results.is_empty()).then_some(0);
                        composer.mention.results = results;
                        // New result set: the row stack restarts at the top.
                        reset_scroll_offset(&composer.mention_scroll);
                    }
                    Err(message) => {
                        composer.mention.results.clear();
                        composer.mention.active = None;
                        composer.mention.error = Some(message);
                    }
                }
                composer.sync_mention_controls(cx);
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    pub(super) fn move_mention(&mut self, delta: isize, cx: &mut Context<Self>) {
        self.mention.active =
            crate::popover::menu_step(self.mention.active, self.mention.results.len(), delta);
        if let Some(active) = self.mention.active {
            // Keep the keyboard cursor visible in the scrolled row stack.
            self.mention_scroll.scroll_to_item(active);
        }
        self.sync_mention_controls(cx);
        cx.notify();
    }

    pub(super) fn dismiss_mention(&mut self, cx: &mut Context<Self>) {
        let dismissed = self.mention.token.as_ref().and_then(|token| {
            self.input
                .read(cx)
                .text()
                .get(token.range.clone())
                .map(|text| (token.range.clone(), text.to_string()))
        });
        self.reset_mention(dismissed, cx);
        cx.notify();
    }

    pub(super) fn accept_mention(&mut self, cx: &mut Context<Self>) {
        let Some(token) = self.mention.token.clone() else {
            return;
        };
        let Some((path, is_dir)) = self
            .mention
            .active
            .and_then(|active| self.mention.results.get(active))
            .map(|result| (result.path.clone(), result.is_dir))
        else {
            return;
        };
        // Bind the reference to its absolute target NOW (spec: an old mention
        // must never re-resolve against a newly selected Space at send time).
        // Search results are root-relative; the root is the one snapshotted
        // with the request — the same root the engine searched.
        let path = match self.mention.root.clone().or_else(|| self.mention_root(cx)) {
            Some(root) => root.join(&path).to_string_lossy().into_owned(),
            None => path,
        };
        self.input.update(cx, |input, cx| {
            input.replace_mention(token.range, &path, is_dir, cx)
        });
        self.reset_mention(None, cx);
        cx.notify();
    }

    /// The root `@` search ran against, for binding results to absolute
    /// targets: the selected chat's cwd, else its space's path, else the
    /// selected Space's path (the engine's own resolution order — shared
    /// with the ⌘P palette through `AppState::search_root`).
    fn mention_root(&self, cx: &App) -> Option<std::path::PathBuf> {
        self.state.read(cx).search_root()
    }

    pub(super) fn render_file_mention_popup(
        &self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let token = self.mention.token.as_ref()?;
        let mut card = crate::popover::popover_card(theme)
            .w_full()
            .max_h(px(320.0))
            .overflow_hidden()
            // GPUI dispatches this captured stream while the thumb is
            // dragged, including when the pointer has left the popup.
            .on_drag_move(cx.listener(Self::on_popup_bar_drag_move))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| this.dismiss_mention(cx)));
        if self.mention.loading && self.mention.results.is_empty() {
            card = card.child(crate::popover::skeleton_rows(
                "file-mention-loading",
                theme,
                3,
                cx.entity_id(),
                cx,
            ));
        } else if let Some(error) = self.mention.error.clone() {
            card = card.child(
                div()
                    .px(px(12.0))
                    .py(px(10.0))
                    .text_size(crate::typography::ui_rems(12.0))
                    .text_color(theme.danger_muted)
                    .child(error),
            );
        } else if self.mention.results.is_empty() {
            card = card.child(
                div()
                    .px(px(12.0))
                    .py(px(10.0))
                    .text_size(crate::typography::ui_rems(12.0))
                    .text_color(theme.text_muted)
                    .child(if token.query.is_empty() {
                        t!("composer_input.mention_popup.no_files")
                    } else {
                        t!("composer_input.mention_popup.no_matches")
                    }),
            );
        } else {
            let mut rows: Vec<gpui::AnyElement> = Vec::with_capacity(self.mention.results.len());
            for (ix, result) in self.mention.results.iter().enumerate() {
                let selected = self.mention.active == Some(ix);
                let (directory, name) = match result.path.rsplit_once('/') {
                    Some((directory, name)) => (directory.to_string(), name.to_string()),
                    None => (String::new(), result.path.clone()),
                };
                rows.push(
                    crate::popover::menu_row(theme, selected, format!("file-mention-result-{ix}"))
                        .id(("file-mention-result", ix))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.mention.active = Some(ix);
                            this.accept_mention(cx);
                        }))
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    crate::icons::icon(if result.is_dir {
                                        crate::icons::FOLDER
                                    } else {
                                        crate::icons::DOCUMENT
                                    })
                                    .size(px(14.0))
                                    .flex_none()
                                    .text_color(theme.text_muted),
                                )
                                .child(
                                    div()
                                        .flex_none()
                                        .text_size(crate::typography::ui_rems(12.5))
                                        .text_color(theme.text)
                                        .child(name),
                                )
                                .when(!directory.is_empty(), |row| {
                                    row.child(
                                        div()
                                            .min_w_0()
                                            .flex_1()
                                            .overflow_hidden()
                                            .truncate()
                                            .text_size(crate::typography::ui_rems(12.5))
                                            .text_color(theme.text_muted)
                                            .child(directory),
                                    )
                                }),
                        )
                        .into_any_element(),
                );
            }
            // Overflowing rows wheel-scroll inside a bounded viewport; the
            // floating rail mirrors the model-list scrollbar treatment.
            card = card.child(
                div()
                    .id("mention-scroll-host")
                    .relative()
                    .on_hover(cx.listener(Self::on_popup_list_hover))
                    .child(
                        div()
                            .id("mention-list")
                            .max_h(px(312.0))
                            .flex()
                            .flex_col()
                            .overflow_y_scroll()
                            .track_scroll(&self.mention_scroll)
                            .children(rows),
                    )
                    .children(self.popup_scrollbar(
                        "mention-scrollbar",
                        &self.mention_scroll,
                        theme,
                        cx,
                    )),
            );
        }
        Some(crate::popover::full_width_menu_above(
            "file-mention-popup",
            card.into_any_element(),
            None,
        ))
    }
    // ---- slash commands ---------------------------------------------------

    /// The cwd the popup's skill entries resolve against (the project root
    /// derives from it).
    fn skills_cwd(&self, cx: &App) -> Option<String> {
        self.state.read(cx).skills_cwd()
    }

    /// Rebuild the merged candidate list from the cached sources: the
    /// loaded skills catalog plus the resolved provider's commands.
    /// Skills disabled on the Skills settings page never enter the menu.
    /// `/side` is offered for the selected chat: the engine answered its task
    /// list, so a side chat can be opened from here.
    pub(super) fn side_offered(&self, cx: &App) -> bool {
        self.state
            .read(cx)
            .selected_chat
            .as_deref()
            .is_some_and(|chat_id| self.state.read(cx).tasks.side_chats_supported(chat_id))
    }

    fn rebuild_slash_candidates(&mut self, cx: &App) {
        let commands = self
            .slash
            .provider
            .as_ref()
            .and_then(|provider| self.slash_cache.get(provider))
            .cloned()
            .unwrap_or_default();
        let side_offered = self.side_offered(cx);
        // `/side` is a UI-owned directive (dynamic-orchestration task 14),
        // not a provider command: it leads the menu where offered, and a
        // provider command of the same name yields to it.
        let commands: Vec<SlashCommand> = commands
            .into_iter()
            .filter(|command| !(side_offered && command.name == super::slash::SIDE_COMMAND))
            .collect();
        let mut candidates = popup_candidates(
            &self.slash.skills,
            &commands,
            &crate::settings::current(cx).disabled_skills,
            self.state.read(cx).target_in_home_space(),
        );
        if side_offered {
            candidates.insert(0, super::slash::side_candidate());
        }
        self.slash.candidates = candidates;
    }

    /// Track the `/` token on every edit: open/refresh the popup, fetch the
    /// skills catalog once per cwd and the provider's command list once per
    /// provider, filter locally per keystroke.
    fn update_slash(&mut self, text: &str, cursor: usize, cx: &mut Context<Self>) {
        let token = slash_token(text, cursor);
        let still_dismissed = token.as_ref().is_some_and(|token| {
            self.slash.dismissed.as_ref().is_some_and(|(range, value)| {
                token.range == *range && text.get(range.clone()) == Some(value.as_str())
            })
        });
        if still_dismissed {
            self.slash.token = None;
            self.sync_mention_controls(cx);
            return;
        }
        self.slash.dismissed = None;
        let provider = self.pickers.read(cx).resolved(cx).provider;
        let cwd = self.skills_cwd(cx);
        let provider_changed = self.slash.provider != provider;
        // Skills are provider-agnostic: only a cwd change (or a fresh open)
        // refetches them — never a provider switch.
        let skills_stale = self.slash.skills_cwd != cwd;
        if token == self.slash.token && !provider_changed && !skills_stale {
            self.refilter_slash(cx);
            return;
        }
        self.slash.token = token.clone();
        self.slash.provider = provider.clone();
        if token.is_none() {
            self.slash.active = None;
            self.sync_mention_controls(cx);
            return;
        }
        // Show what is cached while anything stale is in flight.
        self.slash.error = None;
        self.rebuild_slash_candidates(cx);
        self.refilter_slash(cx);

        // Skills: one ListSkills against the engine for this cwd. Unknown
        // on an older engine: the popup just shows commands.
        if skills_stale {
            self.slash.skills_request = self.slash.skills_request.wrapping_add(1);
            if let Some(engine) = self.state.read(cx).engine().cloned() {
                self.slash.skills_loading = true;
                let cwd = cwd.clone();
                let request = self.slash.skills_request;
                self.slash_skills_task = Some(cx.spawn(async move |this, cx| {
                    let mut params = serde_json::Map::new();
                    if let Some(cwd) = &cwd {
                        params.insert("cwd".into(), cwd.clone().into());
                    }
                    let result = engine
                        .client()
                        .call(methods::LIST_SKILLS, serde_json::Value::Object(params))
                        .await;
                    this.update(cx, |composer, cx| {
                        if composer.slash.skills_request != request {
                            return;
                        }
                        composer.slash.skills_loading = false;
                        match result {
                            Ok(value) => match serde_json::from_value::<SkillListing>(value) {
                                Ok(listing) => {
                                    composer.slash.skills = listing;
                                    composer.slash.skills_cwd = cwd;
                                    composer.rebuild_slash_candidates(cx);
                                }
                                Err(err) => {
                                    tracing::warn!(%err, "skill listing decode failed")
                                }
                            },
                            Err(err) => {
                                tracing::debug!(%err, "skill listing failed");
                                composer.slash.error = Some(skills_error_message(&err));
                            }
                        }
                        composer.refilter_slash(cx);
                    })
                    .ok();
                }));
            } else {
                self.slash.skills_loading = false;
            }
        }

        // Commands: the provider's cached list, or one ListCommands fetch.
        if let Some(provider) = provider.filter(|provider| !self.slash_cache.contains_key(provider))
        {
            self.slash.request = self.slash.request.wrapping_add(1);
            self.slash.loading = true;
            let Some(engine) = self.state.read(cx).engine().cloned() else {
                self.slash.loading = false;
                return;
            };
            let request = self.slash.request;
            self.slash_task = Some(cx.spawn(async move |this, cx| {
                let params = serde_json::json!({ "providerId": provider });
                let result = engine.client().call(methods::LIST_COMMANDS, params).await;
                this.update(cx, |composer, cx| {
                    if composer.slash.request != request {
                        return;
                    }
                    composer.slash.loading = false;
                    match result {
                        Ok(value) => match serde_json::from_value::<Vec<SlashCommand>>(value) {
                            Ok(commands) => {
                                composer.slash_cache.insert(provider, commands);
                                composer.rebuild_slash_candidates(cx);
                            }
                            Err(err) => tracing::warn!(%err, "slash command decode failed"),
                        },
                        Err(err) => {
                            tracing::debug!(%err, "slash command discovery failed");
                            composer.slash.error = Some(slash_error_message(&err));
                        }
                    }
                    composer.refilter_slash(cx);
                })
                .ok();
            }));
        } else {
            self.slash.loading = false;
        }
        cx.notify();
    }

    /// Re-rank the merged candidate list for the current query (pure local
    /// filter over the row titles).
    pub(super) fn refilter_slash(&mut self, cx: &mut Context<Self>) {
        let query = self
            .slash
            .token
            .as_ref()
            .map(|t| t.query.clone())
            .unwrap_or_default();
        let labels: Vec<String> = self
            .slash
            .candidates
            .iter()
            .map(|candidate| candidate.filter_label())
            .collect();
        let mut ranked = crate::popover::filter_indices(&query, &labels);
        // Section order: commands before skills (stable, so within-section
        // match rank survives) — the menu renders contiguous groups under
        // their headers, and `filtered` stays the rendered row order.
        ranked.sort_by_key(|&ix| matches!(self.slash.candidates[ix], SlashCandidate::Skill { .. }));
        self.slash.filtered = ranked;
        self.slash.active = (!self.slash.filtered.is_empty()).then_some(0);
        // A fresh query/reopen restarts the row stack at the top.
        reset_scroll_offset(&self.slash_scroll);
        self.sync_mention_controls(cx);
        cx.notify();
    }

    pub(super) fn move_slash(&mut self, delta: isize, cx: &mut Context<Self>) {
        self.slash.active =
            crate::popover::menu_step(self.slash.active, self.slash.filtered.len(), delta);
        if let Some(active) = self.slash.active {
            // Keep the keyboard cursor visible in the scrolled row stack.
            // `scroll_to_item` indexes the scroll host's direct children,
            // which include the section headers — map the row index to its
            // rendered child index.
            self.slash_scroll.scroll_to_item(slash_row_child_index(
                &self.slash.candidates,
                &self.slash.filtered,
                active,
            ));
        }
        self.sync_mention_controls(cx);
        cx.notify();
    }

    pub(super) fn dismiss_slash(&mut self, cx: &mut Context<Self>) {
        let dismissed = self.slash.token.as_ref().and_then(|token| {
            self.input
                .read(cx)
                .text()
                .get(token.range.clone())
                .map(|text| (token.range.clone(), text.to_string()))
        });
        self.reset_slash(dismissed, cx);
        cx.notify();
    }

    pub(super) fn accept_slash(&mut self, cx: &mut Context<Self>) {
        let Some(token) = self.slash.token.clone() else {
            return;
        };
        let Some(candidate) = self
            .slash
            .active
            .and_then(|active| self.slash.filtered.get(active))
            .and_then(|&ix| self.slash.candidates.get(ix))
            .cloned()
        else {
            return;
        };
        // The title is the fill: `/compact` for a command, the linked
        // skill mention for a skill (ADR-skill-invocation-is-an-inline-mention) — ready for instructions
        // and submit.
        let title = candidate.title();
        // `/side` opens the draft directly (dynamic-orchestration task 14):
        // its own title is already the directive, so filling would leave the
        // input unchanged with the popup reopened on it — Enter would never
        // act. What the user typed ahead of the caret is kept as the content.
        let completed = format!(
            "{}{title}{}",
            &self.input.read(cx).text()[..token.range.start],
            &self.input.read(cx).text()[token.range.end..]
        );
        if self.side_offered(cx)
            && let super::slash::Parsed::Side(_) = super::slash::parse(&completed)
        {
            self.reset_slash(None, cx);
            self.submit_text(completed.trim().to_owned(), cx);
            cx.notify();
            return;
        }
        // `/compact` and `/init` take no arguments, so a selection sends
        // them right away instead of staging one in the input for review;
        // anything else — skills, argument-taking commands, and the mode
        // directives — still fills, so the submitted form is what the user
        // saw.
        let send_now = matches!(
            super::slash::parse(&title),
            super::slash::Parsed::Compact | super::slash::Parsed::Init
        );
        self.reset_slash(None, cx);
        if send_now {
            // Dispatch the completed command directly. Writing it into the
            // input first makes the command flash in the composer and also
            // causes failed compact requests to be restored as draft text.
            self.submit_text(title, cx);
        } else {
            self.input.update(cx, |input, cx| {
                input.replace_plain_token(token.range, &title, cx)
            });
        }
        cx.notify();
    }

    /// Tear down the slash completion (mirrors [`Self::reset_mention`]).
    pub(super) fn reset_slash(
        &mut self,
        dismissed: Option<(Range<usize>, String)>,
        cx: &mut Context<Self>,
    ) {
        let request = self.slash.request.wrapping_add(1);
        let skills_request = self.slash.skills_request.wrapping_add(1);
        self.slash_task = None;
        self.slash_skills_task = None;
        self.slash = SlashState {
            request,
            skills_request,
            dismissed,
            provider: self.slash.provider.clone(),
            ..SlashState::default()
        };
        self.sync_mention_controls(cx);
    }

    pub(super) fn render_slash_popup(
        &self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        // Only while a slash token is active.
        self.slash.token.as_ref()?;
        let candidates = self.slash.candidates.as_slice();
        // Full pill width at the mention card's height budget — both composer
        // completions share the same surface shape.
        let mut card = crate::popover::popover_card(theme)
            .w_full()
            .max_h(px(320.0))
            .overflow_hidden()
            // GPUI dispatches this captured stream while the thumb is
            // dragged, including when the pointer has left the popup.
            .on_drag_move(cx.listener(Self::on_popup_bar_drag_move))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| this.dismiss_slash(cx)));
        let fetching = self.slash.loading || self.slash.skills_loading;
        if fetching && candidates.is_empty() {
            card = card.child(crate::popover::skeleton_rows(
                "slash-loading",
                theme,
                3,
                cx.entity_id(),
                cx,
            ));
        } else if let Some(error) = self.slash.error.clone() {
            card = card.child(
                div()
                    .px(px(12.0))
                    .py(px(10.0))
                    .text_size(crate::typography::ui_rems(12.0))
                    .text_color(theme.danger_muted)
                    .child(error),
            );
        } else if self.slash.filtered.is_empty() {
            card = card.child(
                div()
                    .px(px(12.0))
                    .py(px(10.0))
                    .text_size(crate::typography::ui_rems(12.0))
                    .text_color(theme.text_muted)
                    .child(if candidates.is_empty() {
                        t!("composer_input.slash_popup.none_available")
                    } else {
                        t!("composer_input.slash_popup.no_matches")
                    }),
            );
        } else {
            let mut rows: Vec<gpui::AnyElement> = Vec::with_capacity(self.slash.filtered.len() + 2);
            // Section headers ("Skills" / "Commands") introduce each
            // contiguous group, reference-menu style; `filtered` is already
            // section-ordered.
            let mut in_skills_section: Option<bool> = None;
            for (row_ix, &candidate_ix) in self.slash.filtered.iter().enumerate() {
                let Some(candidate) = candidates.get(candidate_ix) else {
                    continue;
                };
                let is_skill = matches!(candidate, SlashCandidate::Skill { .. });
                if in_skills_section != Some(is_skill) {
                    in_skills_section = Some(is_skill);
                    rows.push(slash_section_header(
                        theme,
                        if is_skill {
                            t!("composer_input.slash_popup.section_skills")
                        } else {
                            t!("composer_input.slash_popup.section_commands")
                        },
                    ));
                }
                let selected = self.slash.active == Some(row_ix);
                let label: SharedString = candidate.row_label().into();
                let description: SharedString = candidate.description().into();
                let root_tag = candidate.root_tag();
                rows.push(
                    crate::popover::menu_row(theme, selected, format!("slash-result-{row_ix}"))
                        .id(("slash-result", row_ix))
                        .debug_selector(move || format!("slash-result-{row_ix}"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.slash.active = Some(row_ix);
                            this.accept_slash(cx);
                        }))
                        // Label and description share one line (reference
                        // style): bold name, muted truncating description,
                        // the source root as a quiet right-aligned tag.
                        .child(
                            crate::icons::icon(candidate.icon())
                                .size(px(15.0))
                                .flex_none()
                                .text_color(if is_skill {
                                    theme.accent
                                } else {
                                    theme.text_muted
                                }),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_size(crate::typography::ui_rems(12.5))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(if is_skill { theme.accent } else { theme.text })
                                .child(label),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .overflow_hidden()
                                .truncate()
                                .text_size(crate::typography::ui_rems(12.5))
                                .text_color(theme.text_muted.opacity(0.75))
                                .child(description),
                        )
                        .when_some(root_tag, |row, tag| {
                            row.child(
                                div()
                                    .flex_none()
                                    .pl(px(8.0))
                                    .text_size(crate::typography::ui_rems(11.0))
                                    .text_color(theme.text_muted.opacity(0.65))
                                    .child(SharedString::from(tag)),
                            )
                        })
                        .into_any_element(),
                );
            }
            // Overflowing rows wheel-scroll inside a bounded viewport; the
            // floating rail mirrors the model-list scrollbar treatment.
            card = card.child(
                div()
                    .id("slash-scroll-host")
                    .relative()
                    .on_hover(cx.listener(Self::on_popup_list_hover))
                    .child(
                        div()
                            .id("slash-list")
                            .max_h(px(312.0))
                            .flex()
                            .flex_col()
                            .overflow_y_scroll()
                            .track_scroll(&self.slash_scroll)
                            .children(rows),
                    )
                    .children(self.popup_scrollbar(
                        "slash-scrollbar",
                        &self.slash_scroll,
                        theme,
                        cx,
                    )),
            );
        }
        // Full pill width above the composer, matching the file-mention popup.
        Some(crate::popover::full_width_menu_above(
            "slash-popup",
            card.into_any_element(),
            None,
        ))
    }

    /// The floating scrollbar rail for a composer popup's scroll host (the
    /// model-list treatment). Callers pass the id and that popup's scroll
    /// handle; the hover/drag interaction state is shared.
    fn popup_scrollbar(
        &self,
        id: &'static str,
        scroll: &gpui::ScrollHandle,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let metrics = self.popup_bar.metrics(scroll)?;
        Some(
            self.popup_bar
                .render_rail(theme, metrics)?
                .id(id)
                .on_hover(cx.listener(Self::on_popup_bar_hover))
                .on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(Self::on_popup_bar_mouse_down),
                )
                .on_drag(crate::popover::MenuScrollbarDrag, |_, _, _, cx| {
                    cx.stop_propagation();
                    cx.new(|_| crate::popover::MenuScrollbarDragGhost)
                })
                .on_mouse_up_out(
                    gpui::MouseButton::Left,
                    cx.listener(Self::on_popup_bar_mouse_up),
                )
                .on_mouse_up(
                    gpui::MouseButton::Left,
                    cx.listener(Self::on_popup_bar_mouse_up),
                )
                .into_any_element(),
        )
    }

    /// The popup whose rows a scrollbar drag is moving — the tokens are
    /// mutually exclusive, so at most one exists.
    fn active_popup_scroll(&self) -> Option<gpui::ScrollHandle> {
        if self.slash.token.is_some() {
            Some(self.slash_scroll.clone())
        } else if self.mention.token.is_some() {
            Some(self.mention_scroll.clone())
        } else {
            None
        }
    }

    fn on_popup_list_hover(
        &mut self,
        hovered: &bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.popup_bar.set_list_hovered(*hovered) {
            cx.notify();
        }
    }

    fn on_popup_bar_hover(&mut self, hovered: &bool, _window: &mut Window, cx: &mut Context<Self>) {
        if self.popup_bar.set_bar_hovered(*hovered) {
            cx.notify();
        }
    }

    fn on_popup_bar_mouse_down(
        &mut self,
        event: &gpui::MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(scroll) = self.active_popup_scroll() else {
            return;
        };
        if !self.popup_bar.begin_press(&scroll, event.position.y) {
            return;
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn on_popup_bar_drag_move(
        &mut self,
        event: &gpui::DragMoveEvent<crate::popover::MenuScrollbarDrag>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(scroll) = self.active_popup_scroll() else {
            return;
        };
        if self.popup_bar.drag_to(&scroll, event.event.position.y) {
            cx.notify();
        }
    }

    fn on_popup_bar_mouse_up(
        &mut self,
        _event: &gpui::MouseUpEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.popup_bar.end_press();
        cx.notify();
    }
}

/// The scroll host child index of `filtered[row_ix]`'s rendered row.
/// `ScrollHandle::scroll_to_item` targets the scroll host's direct
/// children, and the render loop interleaves one `slash_section_header`
/// child per contiguous group with the candidate rows — so replay that
/// layout here (missing candidates render nothing and take no slot).
fn slash_row_child_index(
    candidates: &[SlashCandidate],
    filtered: &[usize],
    row_ix: usize,
) -> usize {
    let mut child = 0;
    let mut in_skills_section: Option<bool> = None;
    for (ix, &candidate_ix) in filtered.iter().enumerate().take(row_ix + 1) {
        let Some(candidate) = candidates.get(candidate_ix) else {
            continue;
        };
        let is_skill = matches!(candidate, SlashCandidate::Skill { .. });
        if in_skills_section != Some(is_skill) {
            in_skills_section = Some(is_skill);
            child += 1;
        }
        if ix == row_ix {
            break;
        }
        child += 1;
    }
    child
}

/// A slash popup section caption ("Skills" / "Commands"), reference-menu
/// style: small, quiet, aligned with the rows' content column.
fn slash_section_header(theme: &Theme, label: Cow<'static, str>) -> gpui::AnyElement {
    div()
        .px(px(12.0))
        .pt(px(8.0))
        .pb(px(3.0))
        .text_size(crate::typography::ui_rems(10.5))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(theme.text_muted.opacity(0.6))
        .child(label)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mention_token_requires_a_token_boundary_and_tracks_full_token() {
        assert_eq!(
            mention_token("Fix @src/com", 12),
            Some(MentionToken {
                range: 4..12,
                query: "src/com".into(),
            })
        );
        assert!(mention_token("mail@example.com", 16).is_none());
        assert!(mention_token("word@file", 9).is_none());
        assert!(mention_token("path/@file", 10).is_none());
        assert_eq!(
            mention_token("See (@lib", 9).map(|token| token.range),
            Some(5..9)
        );
    }

    #[test]
    fn slash_token_only_opens_the_prompt() {
        assert_eq!(
            slash_token("/comp", 5),
            Some(MentionToken {
                range: 0..5,
                query: "comp".into(),
            })
        );
        // The fill replaces only what the caret has crossed of the
        // command word — the word's tail is not swept into the token.
        assert_eq!(
            slash_token("/compact now", 3),
            Some(MentionToken {
                range: 0..3,
                query: "co".into(),
            })
        );
        // A `/` typed ahead of existing prose: the prose is not part of the
        // token — accepting a skill keeps it as the directive's extra text
        // instead of overwriting it (user report).
        assert_eq!(
            slash_token("/hello world", 1),
            Some(MentionToken {
                range: 0..1,
                query: String::new(),
            })
        );
        assert_eq!(slash_token("/重构这个函数", 1).map(|t| t.range), Some(0..1));
        // Not at offset 0 → prose, not a command.
        assert!(slash_token("run /compact", 12).is_none());
        // Cursor past the command word (typing the argument) → closed.
        assert!(slash_token("/goal ship it", 10).is_none());
        // A typed absolute path is not a command.
        assert!(slash_token("/usr/bin", 8).is_none());
        // Bare "/" with cursor at 0 → closed; cursor after it → open-all.
        assert!(slash_token("/", 0).is_none());
        assert_eq!(slash_token("/", 1).map(|t| t.query), Some(String::new()));
    }

    fn command(name: &str) -> SlashCandidate {
        SlashCandidate::Command {
            name: name.into(),
            description: String::new(),
            input_hint: None,
        }
    }

    fn skill(name: &str) -> SlashCandidate {
        SlashCandidate::Skill {
            name: name.into(),
            description: String::new(),
            file: format!("/roots/{name}/SKILL.md"),
            root: holt_proto::SkillRoot::Personal,
        }
    }

    #[test]
    fn slash_row_child_index_counts_section_header_children() {
        // The scroll host's children are [Commands header, cmd rows…,
        // Skills header, skill rows…]; `scroll_to_item` must target the
        // rendered child index, not the filtered row index.
        let candidates = vec![
            command("compact"),
            command("plan"),
            skill("grill"),
            skill("tdd"),
        ];
        let filtered = vec![0, 1, 2, 3];
        assert_eq!(slash_row_child_index(&candidates, &filtered, 0), 1);
        assert_eq!(slash_row_child_index(&candidates, &filtered, 1), 2);
        assert_eq!(slash_row_child_index(&candidates, &filtered, 2), 4);
        assert_eq!(slash_row_child_index(&candidates, &filtered, 3), 5);
    }

    #[test]
    fn slash_row_child_index_tracks_filtered_subsets() {
        let candidates = vec![
            command("compact"),
            command("plan"),
            skill("grill"),
            skill("tdd"),
        ];
        // One section only: a single header precedes the rows.
        assert_eq!(slash_row_child_index(&candidates, &[2, 3], 0), 1);
        assert_eq!(slash_row_child_index(&candidates, &[2, 3], 1), 2);
        // A subset spanning both sections gets both headers.
        assert_eq!(slash_row_child_index(&candidates, &[1, 3], 0), 1);
        assert_eq!(slash_row_child_index(&candidates, &[1, 3], 1), 3);
        // Missing candidates render no row and take no child slot
        // (mirrors the render loop's skip).
        assert_eq!(slash_row_child_index(&candidates, &[0, 99, 1], 2), 2);
    }

    #[test]
    fn dismissed_mentions_reject_stale_responses() {
        let mut state = FileMentionState {
            token: mention_token("@src", 4),
            request: 7,
            ..FileMentionState::default()
        };
        assert!(mention_response_is_current(&state, 7));
        state.request += 1;
        state.token = None;
        assert!(!mention_response_is_current(&state, 7));
        assert!(!mention_response_is_current(&state, 8));
    }
}
