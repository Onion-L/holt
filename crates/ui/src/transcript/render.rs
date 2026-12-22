//! GPUI rendering for the transcript: `render_row` and the shared chip
//! builders, `impl Render for Transcript`, and the paint-side helpers
//! (frame-stats knobs, the ADR-nested-scroll-containers-isolate-wheel-events scroll chaining). Row kinds live in
//! submodules: `user_rows` (skill invocation, compaction divider, bubble
//! strips, working trailer), `turn_card` (ADR-turn-change-sets-and-review change card),
//! `tool_group` (nested chips, detail bodies, subagent tabs), `highlight`
//! (background syntax store). Entity state, sync, and events stay in the
//! facade; this module only reads them.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, BorderStyle, Bounds, ClipboardItem, Context, CursorStyle, MouseButton, ObjectFit,
    SharedString, StyledImage as _, StyledText, Task, TextRun, Window, canvas, div, img, list,
    point, prelude::*, px, quad, size,
};
use holt_doc::{MessagePart, MessageRole, MessageStatus, SubagentStatus, ToolGateState};
use holt_proto::ToolCall;
use holt_proto::TurnChangeSet;

use crate::state::TurnRestoreMark;
use holt_proto::TurnFileChange;
use holt_proto::TurnFileChangeStatus;
use holt_proto::view::tool_chip_content_in;

use super::agent_avatar::{AgentIdentity, AvatarMood, agent_avatar};
use super::model::{
    DirectiveChip, Row, RowKind, ToolItem, UserSkill, fnv1a, format_skill_title, format_timestamp,
    is_agent_call, is_spawn_link, skill_file_display, tool_group_collapses, top_gap_for,
};
use super::question_card;
use super::tool::{
    BLOB_AFFORDANCE_HEIGHT, CHIP_GAP, CHIP_HEIGHT, CHIPS_TOP_PAD, ChipAffordance, OUTPUT_BODY_PAD,
    OUTPUT_LINE_HEIGHT, THOUGHT_VIEWPORT_HEIGHT, ToolDetail, chips_height, detail_height,
    format_kb, tool_group_summary,
};
use super::viewport::{
    SCROLL_BUTTON_THRESHOLD_PX, ViewportFinalizeToken, flavour_seed, flavour_word, format_elapsed,
    sending_bridge,
};
use super::{BlobFetch, FOLD_TWEEN_WINDOW, FoldState, Transcript, TranscriptEvent};
use crate::i18n::t;
use crate::markdown::parser::{Block, BlockTree, InlineRun};
use crate::markdown::render::{self, RenderOptions};
use crate::markdown::selection::content_bounds;
use crate::markdown::veil::RowVeil;
use crate::motion::{self, AnimationExt as _, RESIZE};
use crate::syntax_cache::{DocumentHighlightKey, SyntaxHighlightCache};
use crate::theme::Theme;
use holt_syntax::LanguageId as Lang;

mod highlight;
mod tool_group;
mod turn_card;
mod user_rows;

pub(super) use highlight::HighlightStore;

/// Transcript column max width (holt 46rem).
pub const MAX_CONTENT_WIDTH: f32 = 736.0;

/// User-bubble attachment thumbnails (user-attachments.tsx): 112×80 thumbs in
/// a FIXED-height strip (load-state flips never shift the virtualizer).
pub const ATT_THUMB_W: f32 = 112.0;
pub const ATT_THUMB_H: f32 = 80.0;
pub const ATT_STRIP_H: f32 = ATT_THUMB_H + 10.0;

/// `HOLT_FRAME_STATS=1` logs live-row render-cost percentiles (p50/p95 µs
/// over rolling windows of [`FRAME_STATS_WINDOW`] samples) at `warn` level —
/// the smoothness measurement knob. Off by default; zero cost when off.
fn frame_stats_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED
        .get_or_init(|| std::env::var("HOLT_FRAME_STATS").is_ok_and(|v| !v.is_empty() && v != "0"))
}

const FRAME_STATS_WINDOW: usize = 240;

/// `HOLT_NO_RENDER_CACHE=1` bypasses the cross-frame flatten cache — the
/// A/B knob for the frame-cost measurement above.
fn render_cache_disabled() -> bool {
    static DISABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *DISABLED.get_or_init(|| {
        std::env::var("HOLT_NO_RENDER_CACHE").is_ok_and(|v| !v.is_empty() && v != "0")
    })
}

fn record_live_frame_us(us: u64) {
    thread_local! {
        static SAMPLES: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
    }
    SAMPLES.with(|s| {
        let mut s = s.borrow_mut();
        s.push(us);
        if s.len() >= FRAME_STATS_WINDOW {
            s.sort_unstable();
            let p50 = s[s.len() / 2];
            let p95 = s[s.len() * 95 / 100];
            let max = *s.last().unwrap();
            tracing::warn!(
                n = s.len(),
                p50_us = p50,
                p95_us = p95,
                max_us = max,
                "live-row render cost"
            );
            s.clear();
        }
    });
}

/// ADR-nested-scroll-containers-isolate-wheel-events chaining for a nested reading viewport (skill body, compaction
/// summary) inside the transcript list: the occluded div owns the wheel only
/// while it can move, and whatever it could NOT absorb is forwarded to the
/// outer list so the gesture continues instead of dead-ending at the
/// boundary. The div's built-in scroll listener applies the delta
/// (unclamped) before bubble dispatch reaches this handler, so the tracked
/// offset sitting past its clamp IS the unabsorbed remainder. The handle is
/// written back clamped so a second wheel event in the same frame cannot
/// re-forward the same overshoot. Returns the forwarded distance — zero when
/// the body absorbed the whole delta.
pub(super) fn forward_scroll_remainder(
    list: &gpui::ListState,
    handle: &gpui::ScrollHandle,
) -> gpui::Pixels {
    let offset = handle.offset();
    let clamped_y = offset.y.clamp(-handle.max_offset().y, px(0.0));
    let remainder = offset.y - clamped_y;
    if remainder != px(0.0) {
        handle.set_offset(gpui::point(offset.x, clamped_y));
        list.scroll_by(-remainder);
    }
    remainder
}

impl Transcript {
    /// The row-external vertical pads `render_row` applies at `ix`: the top
    /// turn gap and the bottom clearance. Shared with the change card's
    /// fold, whose closed painted base is card chrome + these pads —
    /// computed from the SAME live state at click time rather than cached
    /// from a render, so a click can never inherit a stale geometry.
    pub(super) fn row_outer_pads(&self, ix: usize, row: &Row) -> (f32, f32) {
        // The viewport spans the full window (under the titlebar overlay on
        // macOS/Linux): the first row's gap adds the titlebar's height so a
        // top-scrolled transcript rests below the chrome it scrolls under.
        // Windows draws a dedicated strip in normal flow, so only the
        // breathing room remains. The right pane already pads for the
        // titlebar — an override instance's first row keeps only the
        // ordinary turn gap, or the content sits double-chrome low.
        let top_gap = if ix == 0 {
            if self.doc_override.is_some() {
                Theme::SPACE_LG
            } else {
                Theme::chrome_top_inset() + Theme::SPACE_LG + 10.0
            }
        } else {
            top_gap_for(ix.checked_sub(1).and_then(|i| self.rows.get(i)), row)
        };
        // The last row must clear the composer/status stack the transcript
        // scrolls under, with extra breathing room above it.
        let bottom_pad = if ix + 1 == self.rows.len() {
            let runway = self
                .own_turn
                .as_ref()
                .filter(|anchor| {
                    self.rows
                        .iter()
                        .any(|candidate| candidate.entry_id == anchor.message_id)
                })
                .map_or(0.0, |anchor| anchor.runway);
            self.bottom_clearance + Theme::TRANSCRIPT_FADE_BAND + 8.0 + runway
        } else {
            0.0
        };
        (top_gap, bottom_pad)
    }

    fn render_row(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(row) = self.rows.get(ix).cloned() else {
            return gpui::Empty.into_any_element();
        };
        let theme = Theme::of(cx).clone();
        let (top_gap, bottom_pad) = self.row_outer_pads(ix, &row);
        // Live-run loader rides under the LAST row's content (above its
        // clearance pad), so it sits right beneath the working reply.
        let trailer = (ix + 1 == self.rows.len())
            .then(|| self.render_working_trailer(cx))
            .flatten();

        let timeline_view = self.chat_id.clone().and_then(|chat_id| {
            if !row.entry_id.starts_with("timeline:") {
                return None;
            }
            let tasks = &self.state.read(cx).tasks;
            let record_id = tasks.timeline_index(&chat_id).iter().find_map(|entry| {
                (row.entry_id == format!("timeline:{}:reply", entry.id)
                    || row.entry_id == format!("timeline:{}", entry.id))
                .then(|| entry.id.clone())
            })?;
            tasks
                .timeline_body(&chat_id, &record_id)
                .cloned()
                .map(|view| (chat_id, record_id, view))
        });
        let inner: AnyElement = match &row.kind {
            RowKind::User {
                text,
                raw,
                mentions,
                attachments,
                badges,
                skill,
                directive_chip,
                pending,
            } => {
                let attachments = attachments.clone();
                let badges = badges.clone();
                let text = text.clone();
                let raw = raw.clone();
                let mentions = mentions.clone();
                let skill = skill.clone();
                let directive_chip = *directive_chip;
                let pending = *pending;
                let mut targets: Vec<crate::image_viewer::ViewerTarget> = attachments
                    .iter()
                    .map(|a| crate::image_viewer::ViewerTarget {
                        path: a.path.clone().into(),
                        label: a.name.clone().into(),
                    })
                    .collect();
                for mention in mentions
                    .iter()
                    .filter(|m| !m.is_dir && crate::images::is_image_path(&m.path))
                {
                    if !targets.iter().any(|t| t.path == mention.path) {
                        targets.push(crate::image_viewer::ViewerTarget {
                            path: mention.path.clone(),
                            label: std::path::Path::new(mention.path.as_ref())
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .into_owned()
                                .into(),
                        });
                    }
                }
                let weak = cx.weak_entity();
                let inline_targets = targets.clone();
                let image_open: ImageOpen = Rc::new(move |path, window, cx| {
                    if let Some(index) = inline_targets.iter().position(|t| t.path.as_ref() == path)
                    {
                        weak.update(cx, |this, cx| {
                            this.open_image_viewer(inline_targets.clone(), index, window, cx)
                        })
                        .ok();
                    }
                });
                // Skill mention chips open the SKILL.md in the sidebar's file
                // tab — the same shell-facing event the invocation chip uses,
                // never an external open.
                let skill_weak = cx.weak_entity();
                let skill_open: SkillOpen = Rc::new(move |path, _window, cx| {
                    skill_weak
                        .update(cx, |_, cx| {
                            cx.emit(super::TranscriptEvent::OpenSkillFile {
                                path: path.to_string(),
                            });
                        })
                        .ok();
                });
                // Chip-projected bubbles copy canonical Markdown: the raw
                // body plus a display→raw chip table (ADR-skill-invocation-is-an-inline-mention).
                let copy_map =
                    (!mentions.is_empty()).then(|| crate::markdown::selection::CopyMap {
                        raw: raw.to_string(),
                        chips: mentions
                            .iter()
                            .map(|span| (span.range.clone(), span.raw_range.clone()))
                            .collect(),
                    });
                // Attachment thumbnails ride ABOVE the bubble, right-aligned
                // (chat-view.tsx RowView: UserAttachmentStrip then the text
                // HStack); image-only sends show no bubble at all.
                let mut column = div().w_full().flex().flex_col();
                if !attachments.is_empty() {
                    column = column.child(self.render_user_attachments(
                        &row.id,
                        &attachments,
                        targets,
                        cx,
                    ));
                }
                if !badges.is_empty() {
                    column = column.child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .justify_end()
                            .items_center()
                            .gap(px(6.0))
                            .pb(px(6.0))
                            .children(badges.iter().enumerate().map(|(bix, badge)| {
                                crate::badges::render(
                                    SharedString::from(format!("{}#badge{bix}", row.id)),
                                    badge,
                                    &theme,
                                )
                            })),
                    );
                }
                if !text.is_empty() || skill.is_some() {
                    let clicks = BubbleClicks {
                        image_open: Some(image_open),
                        skill_open: Some(skill_open),
                        copy_map,
                        selection: self.selection.clone(),
                    };
                    let bubble_child = match (skill, directive_chip) {
                        (Some(skill), _) => self
                            .render_user_skill(&row.id, &skill, &text, &mentions, &theme, clicks),
                        (None, Some(chip)) => {
                            render_user_directive(&row.id, chip, text, mentions, &theme, clicks)
                        }
                        (None, None) => user_bubble_text_with_chip(
                            &row.id, text, mentions, None, &theme, clicks,
                        )
                        .into_any_element(),
                    };

                    // `min_w_0` is load-bearing on BOTH the wrapper column (the
                    // justify_end row's flex item) and the bubble inside it: gpui
                    // text answers min/max-content probes with its UNWRAPPED width,
                    // so without it the automatic min-size is the full single-line
                    // width — the flex item can't shrink, `justify_end` pushes the
                    // overflow off the left edge, and long prompts render as one
                    // clipped line instead of wrapping inside the 80% column cap.
                    let bubble = div()
                        .min_w_0()
                        .max_w(px(MAX_CONTENT_WIDTH * 0.8))
                        .bg(crate::theme::user_bubble_bg())
                        .rounded(px(Theme::BUBBLE_RADIUS))
                        .px(px(16.0))
                        .py(px(10.0))
                        .text_size(crate::typography::ui_rems(14.0))
                        .line_height(crate::typography::ui_rems(22.0))
                        .text_color(theme.text)
                        .when(pending, |el| el.opacity(0.65))
                        .child(bubble_child);
                    column = column.child(
                        div()
                            .w_full()
                            .flex()
                            .justify_end()
                            .child(div().min_w_0().flex().flex_col().items_end().child(bubble)),
                    );
                }
                column.into_any_element()
            }
            RowKind::Markdown { tree, block_ix } => {
                let opts = RenderOptions {
                    row_key: row.id.clone(),
                    veil: None,
                    cache: (!render_cache_disabled()).then(|| self.render_cache.clone()),
                    now: Instant::now(),
                    copy: Some(self.copy_ui_for(&row.id, cx)),
                    mermaid_ui: Some(self.mermaid_ui_for(&row.id, tree, cx)),
                    selection: Some(self.selection.clone()),
                };
                let highlight = self.code_highlight_for(&row.id, tree, Some(*block_ix), cx);
                let mermaid = self.mermaid_for(&row.id, tree, Some(*block_ix), cx);
                let Some(top) = tree.blocks.get(*block_ix) else {
                    return gpui::Empty.into_any_element();
                };
                render::render_block(
                    &top.block,
                    *block_ix,
                    *block_ix,
                    &opts,
                    &theme,
                    window,
                    highlight
                        .get(block_ix)
                        .and_then(|o| o.as_deref())
                        .map(|document| document.lines.as_slice()),
                    mermaid.get(block_ix).cloned().flatten().as_ref(),
                )
            }
            RowKind::LiveMarkdown { tree, block_ix } => {
                // Per-appended-chunk fade veil (opacity only — layout commits
                // instantly). Reduced motion renders with no veil at all.
                // Baseline rows (text already streamed when the transcript
                // attached) start seeded: the existing reply must not fade in
                // on a session switch — only fresh appends animate.
                let veil = (!motion::reduced_motion(cx)).then(|| {
                    self.veils
                        .entry(row.id.clone())
                        .or_insert_with(|| {
                            if self.veil_baseline.contains(&row.id) {
                                Rc::new(RefCell::new(RowVeil::seeded()))
                            } else {
                                Rc::default()
                            }
                        })
                        .clone()
                });
                let opts = RenderOptions {
                    row_key: row.id.clone(),
                    veil: veil.clone(),
                    cache: (!render_cache_disabled()).then(|| self.render_cache.clone()),
                    now: Instant::now(),
                    copy: Some(self.copy_ui_for(&row.id, cx)),
                    mermaid_ui: Some(self.mermaid_ui_for(&row.id, tree, cx)),
                    selection: Some(self.selection.clone()),
                };
                let highlight = self.code_highlight_for(&row.id, tree, Some(*block_ix), cx);
                let mermaid = self.mermaid_for(&row.id, tree, Some(*block_ix), cx);
                let Some(top) = tree.blocks.get(*block_ix) else {
                    return gpui::Empty.into_any_element();
                };
                let timer = frame_stats_enabled().then(Instant::now);
                let el = render::render_block(
                    &top.block,
                    *block_ix,
                    *block_ix,
                    &opts,
                    &theme,
                    window,
                    highlight
                        .get(block_ix)
                        .and_then(|o| o.as_deref())
                        .map(|document| document.lines.as_slice()),
                    mermaid.get(block_ix).cloned().flatten().as_ref(),
                );
                if let Some(start) = timer {
                    record_live_frame_us(start.elapsed().as_micros() as u64);
                }
                // The attach pass for this row is done (every element rendered
                // above seeded its baseline synchronously): elements appearing
                // from the NEXT pass on are newly streamed and fade normally.
                if let Some(veil) = &veil {
                    veil.borrow_mut().finish_seeding();
                }
                // Drive the veil clock: while any chunk is still dissolving,
                // repaint next frame (self-limiting — one callback per frame).
                if veil.is_some_and(|v| v.borrow().is_fading()) {
                    let id = cx.entity_id();
                    window.on_next_frame(move |_, cx| cx.notify(id));
                }
                el
            }
            RowKind::ToolGroup { tools, auto_open } => {
                self.render_tool_group(&row.id, tools, *auto_open, &theme, cx)
            }
            RowKind::InputChip { header, resolved } => {
                input_chip(header.clone(), *resolved, &theme)
            }
            RowKind::SkillChip {
                name,
                file,
                content,
                pending,
            } => match content {
                // An invocation: the collapsible process row that opens the
                // agent's reply — expand to see the exact `<skill>` block
                // the model received, thinking-style.
                Some(content) => {
                    self.render_skill_invocation(&row.id, name, file, content, *pending, &theme, cx)
                }
                // A read collapse: the compact pointer chip.
                None => {
                    let open = (!file.is_empty()).then(|| {
                        let path = file.trim_start_matches("file://").to_string();
                        cx.listener(move |_, _, _, cx| {
                            cx.emit(super::TranscriptEvent::OpenSkillFile { path: path.clone() });
                        })
                    });
                    skill_chip(name.clone(), file.clone(), *pending, open, &theme)
                }
            },
            RowKind::ErrorChip { message, details } => {
                let details_open = self
                    .folds
                    .get(&row.id)
                    .is_some_and(|fold| fold.open.unwrap_or(false));
                let copied = self.copied_error.as_ref() == Some(&row.id);
                error_chip(
                    &row.id,
                    message.clone(),
                    details.as_deref(),
                    details_open,
                    copied,
                    &theme,
                    cx,
                )
            }
            RowKind::RetryChip {
                retry_id,
                attempt,
                max_retries,
                delay_ms,
                retry_at_ms,
                error,
            } => {
                let details_open = self
                    .folds
                    .get(&row.id)
                    .is_some_and(|fold| fold.open.unwrap_or(false));
                let chat_id = self.chat_id.clone().or_else(|| self.doc_override.clone());
                retry_chip(
                    &row.id,
                    *attempt,
                    *max_retries,
                    *delay_ms,
                    *retry_at_ms,
                    error.clone(),
                    chat_id.map(|chat_id| (chat_id, *retry_id)),
                    details_open,
                    &theme,
                    cx,
                )
            }
            RowKind::Notice { message } => notice_row(message.clone(), &theme),
            RowKind::Workflow {
                call_id,
                name,
                status,
                tokens,
                graph,
            } => self.render_workflow_row(call_id, name, *status, *tokens, graph.as_ref(), cx),
            RowKind::GoalEnd { message, event } => goal_end_row(message.clone(), *event, &theme),
            RowKind::GoalRound {
                label,
                reason,
                prompt,
                footer_owner,
            } => {
                let footer = self.goal_round_footer(&row, footer_owner.as_ref(), &theme, cx);
                self.render_goal_round(&row.id, label, reason, prompt, footer, &theme, cx)
            }
            RowKind::CompactionDivider { summary } => {
                self.render_compaction_divider(&row.id, summary, &theme, window, cx)
            }
            RowKind::PlanApproval { content, state } => {
                self.render_plan_approval_card(&row.id, content, state, &theme)
            }
            RowKind::ModelProposal {
                proposal_id,
                targets,
                summary,
                lines,
                state,
            } => self.render_model_proposal_card(
                &row.id,
                proposal_id,
                targets,
                summary,
                lines,
                *state,
                &theme,
                cx,
            ),
            RowKind::ProviderChoice {
                card_id,
                options,
                chosen,
                state,
            } => self.render_provider_choice_card(
                &row.id,
                card_id,
                options,
                chosen.as_ref(),
                *state,
                &theme,
                cx,
            ),
            RowKind::QuestionCard {
                questions,
                answers,
                state,
            } => question_card::render_question_card(questions, answers, *state, &theme),
            RowKind::KeyRequest {
                card_id,
                provider_id,
                provider_name,
                destination,
                state,
            } => self.render_key_request_card(
                &row.id,
                (card_id, provider_id, provider_name),
                destination,
                *state,
                &theme,
                cx,
            ),
            RowKind::TurnChangeCard {
                change_set,
                restore,
            } => self.render_turn_change_card(&row.id, change_set, *restore, &theme, cx),
        };

        // Main-timeline actions (task 32/37): retry a failed busy reply
        // with its original request identity, or open/recheck the task a
        // report row names. Only the row's own entry id gets them.
        let inner = match timeline_view {
            Some((chat_id, record_id, view)) => {
                let mut actions: Vec<AnyElement> = Vec::new();
                if view.record.kind == holt_rpc::orchestration::TimelineRecordKind::BusyReply
                    && view.record.status == holt_rpc::orchestration::TimelineRecordStatus::Failed
                    && row.entry_id.ends_with(":reply")
                {
                    let chat = chat_id.clone();
                    let record = record_id.clone();
                    actions.push(
                        div()
                            .id(SharedString::from(format!("timeline-retry-{record_id}")))
                            .debug_selector(|| "timeline-retry".into())
                            .flex_none()
                            .h(px(24.0))
                            .px(px(8.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(theme.border)
                            .cursor_pointer()
                            .hover(|el| el.bg(theme.ink(0.06)))
                            .text_size(crate::typography::ui_rems(12.0))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .child(t!("conversation_transcript.timeline.retry_busy_reply"))
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(super::TranscriptEvent::RetryTimelineRecord {
                                    chat_id: chat.clone(),
                                    record_id: record.clone(),
                                });
                            }))
                            .into_any_element(),
                    );
                }
                if view.record.kind == holt_rpc::orchestration::TimelineRecordKind::TaskReport
                    && view.record.status
                        == holt_rpc::orchestration::TimelineRecordStatus::Completed
                    && let Some(report) = view.report.as_ref()
                    && let Some(task_id) = report.task_id.clone()
                {
                    let chat = chat_id.clone();
                    let task = task_id.clone();
                    let title = report.task_title.clone().unwrap_or_else(|| task_id.clone());
                    actions.push(
                        div()
                            .id(SharedString::from(format!("timeline-open-{record_id}")))
                            .debug_selector(|| "timeline-open-task".into())
                            .flex_none()
                            .h(px(24.0))
                            .px(px(8.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(theme.border)
                            .cursor_pointer()
                            .hover(|el| el.bg(theme.ink(0.06)))
                            .text_size(crate::typography::ui_rems(12.0))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .child(t!("conversation_transcript.timeline.open_task"))
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(super::TranscriptEvent::OpenTimelineTask {
                                    chat_id: chat.clone(),
                                    task_id: task.clone(),
                                    title: title.clone(),
                                });
                            }))
                            .into_any_element(),
                    );
                    let chat = chat_id.clone();
                    let task = task_id.clone();
                    let revision = report.revision;
                    actions.push(
                        div()
                            .id(SharedString::from(format!("timeline-recheck-{record_id}")))
                            .debug_selector(|| "timeline-recheck".into())
                            .flex_none()
                            .h(px(24.0))
                            .px(px(8.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(theme.border)
                            .cursor_pointer()
                            .hover(|el| el.bg(theme.ink(0.06)))
                            .text_size(crate::typography::ui_rems(12.0))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .child(t!("conversation_transcript.timeline.recheck"))
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(super::TranscriptEvent::RecheckTimelineReport {
                                    chat_id: chat.clone(),
                                    task_id: task.clone(),
                                    revision,
                                });
                            }))
                            .into_any_element(),
                    );
                }
                if actions.is_empty() {
                    inner
                } else {
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .child(inner)
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .children(actions),
                        )
                        .into_any_element()
                }
            }
            None => inner,
        };

        // Hover-revealed metadata strip: a RESERVED 32px lane under the
        // entry's last row. Timestamp, copy action, and copied feedback only
        // flip visibility/content, so none of them shifts the virtualizer.
        // User entries align end (under the bubble), assistant entries start.
        // Both read timestamp first, then the copy action.
        let is_user_row = matches!(row.kind, RowKind::User { .. });
        let hovered = self
            .hovered_entry
            .as_ref()
            .is_some_and(|(_, entry)| entry == &row.entry_id);
        let copied_message = self.copied_message.as_ref() == Some(&row.entry_id);
        let copy_text = row.copy_text.clone();
        let copy_entry_id = row.entry_id.clone();
        // A user row's rewind affordance
        // (ADR-rewind-to-a-message-is-all-or-nothing): the main chat's
        // settled rows only — never a subagent tab, never a pending echo
        // (not in the transcript yet). While a Turn runs the rewind is an
        // interrupt: the engine stops it and waits out its settle.
        let rewind_chat = if is_user_row && self.doc_override.is_none() {
            self.chat_id.clone()
        } else {
            None
        };
        let rewind_text = rewind_chat.as_deref().and_then(|_| {
            self.state
                .read(cx)
                .transcript
                .iter()
                .find(|entry| entry.id == row.entry_id.as_ref())
                .map(|entry| {
                    entry
                        .parts
                        .iter()
                        .filter_map(|part| match part {
                            MessagePart::Text { text, .. } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n\n")
                })
        });
        let rewind_entry_id = row.entry_id.clone();
        let strip = row
            .timestamp
            .filter(|_| !matches!(row.kind, RowKind::GoalRound { .. }))
            .map(|ms| {
                let timestamp = footer_timestamp(ms, &theme);
                let copy = copy_text.map(|text| {
                    self.footer_copy_button(copy_entry_id.clone(), text, copied_message, &theme, cx)
                });
                let metadata = div()
                    .flex()
                    .flex_row()
                    .items_center()
                    // The tight code-chip rhythm (markdown/render.rs): the
                    // buttons' invisible padding already separates the
                    // glyphs, so a wider gap reads as floating icons.
                    .gap(px(4.0));
                let rewind = rewind_text.map(|text| {
                    let entry_id = rewind_entry_id.clone();
                    let chat_id = rewind_chat.clone().unwrap_or_default();
                    crate::rewind::rewind_button(
                        SharedString::from(format!("rewind-message-{entry_id}")),
                        &theme,
                        cx.listener(move |_, _, _, cx| {
                            cx.emit(TranscriptEvent::RewindToMessage {
                                chat_id: chat_id.clone(),
                                message_id: entry_id.to_string(),
                                text: text.clone(),
                            });
                        }),
                    )
                });
                let metadata = metadata.child(timestamp).children(copy).children(rewind);
                // The reserved lane is the test surface for the strip's
                // hover-revealed affordances (its bounds survive the reveal).
                let lane_id = row.id.clone();
                div()
                    .debug_selector(move || format!("meta-strip-{lane_id}"))
                    .h(px(Theme::SPACE_SM + 20.0))
                    .pt(px(Theme::SPACE_SM))
                    .w_full()
                    .flex()
                    .items_center()
                    // No horizontal inset: the original's `px-1` netted out flush
                    // because its message text was inset by the same amount (group
                    // padding 4 + inner VStack 4 = 8 = group 4 + px-1 4). Here the
                    // markdown text / user bubble sit AT the content column edges,
                    // so the label must too — assistant label's left edge on the
                    // text's first-character x, user label's right edge on the
                    // bubble's right edge (user-reported 4px drift).
                    .when(is_user_row, |el| el.justify_end())
                    .when(hovered, |el| {
                        el.child(motion::fade_quick(
                            SharedString::from(format!("meta-{}", row.id)),
                            metadata,
                        ))
                    })
            });
        let caption = (is_user_row
            && self.doc_override.is_none()
            && self
                .rows
                .iter()
                .position(|r| matches!(r.kind, RowKind::User { .. }))
                == Some(ix))
        .then(|| self.render_run_caption(&theme, cx))
        .flatten();
        let entry_id = row.entry_id.clone();
        let row_id = row.id.clone();
        div()
            .id(row.id.clone())
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if *hovered {
                    let next = Some((row_id.clone(), entry_id.clone()));
                    if this.hovered_entry != next {
                        let entry_changed = this
                            .hovered_entry
                            .as_ref()
                            .is_none_or(|(_, entry)| entry != &entry_id);
                        this.hovered_entry = next;
                        if entry_changed {
                            cx.notify();
                        }
                    }
                } else if this
                    .hovered_entry
                    .as_ref()
                    .is_some_and(|(row, _)| row == &row_id)
                {
                    // Only the row that OWNS the current reveal may clear it —
                    // a stale leave from an earlier row must not blank the
                    // strip the newly entered row just lit.
                    this.hovered_entry = None;
                    cx.notify();
                }
            }))
            .w_full()
            .flex()
            .justify_center()
            .pt(px(top_gap))
            .pb(px(bottom_pad))
            // Wide gutters (holt `px-4 @3xl:px-12`) around the 46rem column.
            .px(px(48.0))
            .child(
                div()
                    .w_full()
                    .max_w(px(MAX_CONTENT_WIDTH))
                    .min_w_0()
                    .children(caption)
                    .child(inner)
                    .children(strip)
                    .children(trailer),
            )
            .into_any_element()
    }

    /// A Routine run chat's caption over its first message, read from the
    /// Chat's run marker (never agent events): "◷ name", "· 补跑" for a
    /// Catch-up run. Clicking opens the Routine while it still exists.
    fn render_run_caption(&self, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let state = self.state.read(cx);
        let marker = state.selected_chat_row()?.routine_run.clone()?;
        let exists = state
            .routines
            .iter()
            .any(|view| view.routine.id == marker.routine_id);
        let mut label = marker.routine_name.clone();
        if marker.missed_fires > 0 {
            label.push_str(&t!("conversation_transcript.run_caption.catchup"));
        }
        let routine_id = marker.routine_id;
        let caption = div()
            .id("run-caption")
            .debug_selector(|| "run-caption".into())
            .max_w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(5.0))
            .text_size(crate::typography::ui_rems(12.0))
            .text_color(theme.text_muted.opacity(0.7))
            .child(
                crate::icons::icon(crate::icons::CLOCK_CIRCLE)
                    .size(px(12.0))
                    .flex_none()
                    .text_color(theme.text_muted.opacity(0.7)),
            )
            .child(div().min_w_0().truncate().child(SharedString::from(label)))
            .when(exists, |el| {
                el.cursor_pointer()
                    .hover(|s| s.text_color(theme.text))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(TranscriptEvent::OpenRoutine {
                            routine_id: routine_id.clone(),
                        });
                    }))
            });
        Some(
            div()
                .w_full()
                .flex()
                .justify_end()
                .pb(px(6.0))
                .child(caption)
                .into_any_element(),
        )
    }

    /// Copy-button wiring for one row's code blocks ([`render::CopyUi`]):
    /// click writes the block's code to the clipboard and shows a transient
    /// "Copied" check on that block for ~1.2s (overlay — no layout shift).
    fn copy_ui_for(&self, row_id: &SharedString, cx: &mut Context<Self>) -> render::CopyUi {
        let copied_ix = self
            .copied_code
            .as_ref()
            .filter(|(id, _)| id == row_id)
            .map(|(_, ix)| *ix);
        let row_key = row_id.clone();
        let entity = cx.weak_entity();
        let handler: Rc<render::CopyHandler> = Rc::new(move |ix, code, _window, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(code.to_string()));
            let row_key = row_key.clone();
            entity
                .update(cx, |this, cx| {
                    this.copied_code = Some((row_key, ix));
                    this.copied_clear = Some(cx.spawn(async move |this, cx| {
                        cx.background_executor()
                            .timer(Duration::from_millis(1200))
                            .await;
                        this.update(cx, |this, cx| {
                            this.copied_code = None;
                            this.copied_clear = None;
                            cx.notify();
                        })
                        .ok();
                    }));
                    cx.notify();
                })
                .ok();
        });
        render::CopyUi { handler, copied_ix }
    }

    /// Request highlights for the code blocks of a tree. `only` limits to one
    /// block index (split rows); `None` covers the whole tree (live rows).
    fn code_highlight_for(
        &mut self,
        row_id: &SharedString,
        tree: &Arc<BlockTree>,
        only: Option<usize>,
        cx: &mut Context<Self>,
    ) -> HashMap<usize, Option<Arc<holt_syntax::HighlightedDocument>>> {
        let mut out = HashMap::new();
        for (ix, top) in tree.blocks.iter().enumerate() {
            if only.is_some_and(|o| o != ix) {
                continue;
            }
            if let Block::CodeBlock { language, code, .. } = &top.block
                && let Some(lang) = language
                    .as_deref()
                    .and_then(holt_syntax::language_for_alias)
            {
                out.insert(
                    ix,
                    self.highlights.request(row_id.clone(), ix, lang, code, cx),
                );
            }
        }
        out
    }

    /// Request diagram images for the mermaid code blocks of a tree (same
    /// shape as [`Self::code_highlight_for`]); `None` until the background
    /// render lands — those blocks display the code until then.
    fn mermaid_for(
        &mut self,
        row_id: &SharedString,
        tree: &Arc<BlockTree>,
        only: Option<usize>,
        cx: &mut Context<Self>,
    ) -> HashMap<usize, Option<Arc<gpui::RenderImage>>> {
        let mut out = HashMap::new();
        for (ix, top) in tree.blocks.iter().enumerate() {
            if only.is_some_and(|o| o != ix) {
                continue;
            }
            if let Block::CodeBlock {
                language,
                code,
                closed: true,
            } = &top.block
                && crate::markdown::mermaid::is_mermaid(language.as_deref())
                && crate::markdown::mermaid::supported_diagram(code)
            {
                out.insert(ix, self.mermaids.request(row_id.clone(), ix, code, cx));
            }
        }
        out
    }

    /// Wheel-zoom wiring for one row's diagrams ([`render::MermaidUi`]):
    /// zooms are baked per frame (render-time read), wheel steps route back
    /// to this entity's [`MermaidStore`](crate::markdown::mermaid::MermaidStore).
    fn mermaid_ui_for(
        &self,
        row_id: &SharedString,
        tree: &Arc<BlockTree>,
        cx: &mut Context<Self>,
    ) -> render::MermaidUi {
        let row_key = row_id.clone();
        let zooms: HashMap<usize, (f32, f32)> = (0..tree.blocks.len())
            .map(|ix| {
                let zoom = self.mermaids.zoom_for(&row_key, ix);
                let raster = self.mermaids.raster_zoom_for(&row_key, ix);
                (ix, (zoom, raster))
            })
            .collect();
        let rasters = zooms.clone();
        let entity = cx.weak_entity();
        let reset_entity = entity.clone();
        let step_row = row_key.clone();
        let handler = Rc::new(
            move |ix: usize, factor: f32, _window: &mut Window, cx: &mut gpui::App| {
                let row_key = step_row.clone();
                entity
                    .update(cx, |this, cx| {
                        this.mermaids.zoom_step(row_key, ix, factor, cx);
                    })
                    .ok();
            },
        );
        let reset_row = row_key.clone();
        let reset = Rc::new(move |ix: usize, _window: &mut Window, cx: &mut gpui::App| {
            let row_key = reset_row.clone();
            reset_entity
                .update(cx, |this, cx| {
                    this.mermaids.zoom_reset(row_key, ix, cx);
                })
                .ok();
        });
        render::MermaidUi {
            zoom: Rc::new(move |ix| zooms.get(&ix).map_or(1.0, |z| z.0)),
            raster_zoom: Rc::new(move |ix| rasters.get(&ix).map_or(1.0, |z| z.1)),
            handler,
            reset,
        }
    }
}

/// Whether an AUTO-derived open state flipped on a row the user hasn't
/// pinned — the streaming tail moving off a trailing group, a thought losing
/// the tail, or the settle. `last_auto` is `None` until first sight: a row
/// APPEARS at its height, and only a flip on an already-rendered row arms
/// the height tween. Pure.
fn auto_flip_armed(pinned: Option<bool>, last_auto: Option<bool>, auto_now: bool) -> bool {
    pinned.is_none() && last_auto.is_some_and(|last| last != auto_now)
}

/// A sent message's text with its file-mention chips. The same recipe as the
/// markdown renderer's inline code (`flat_text_element`): chip ranges shape in
/// the mono font at the spectrum's `code_text`, [`StyledText`] supplies wrapped glyph
/// geometry through its layout handle, and a canvas paints the rounded
/// `code_wash` *beneath* the glyphs — so chips wrap, clip, and scroll exactly
/// like the text they decorate.
///
/// Per-frame cost while an assistant message streams below: shaping hits
/// gpui's line-layout cache (identical text + runs ⇒ reuse) and the underlay
/// repaints O(chips) quads — no layout work, no re-projection (spans were
/// computed once in `model::rows_for_entry`).
/// A leading skill chip inside the bubble text: `range` covers the label
/// (always at offset 0), `open_url` is the click-through to its source file.
struct SkillChipRun {
    range: std::ops::Range<usize>,
    open_url: Option<String>,
}

/// A leading directive chip at the bubble text's head: the legacy `/skill`
/// invocation (accent ink on the accent wash, a click-through to its source
/// file) or a `/goal` arming (white ink on a neutral wash with the target
/// icon in the gutter — the composer's own treatment, never the accent).
enum LeadingChip {
    Skill(SkillChipRun),
    /// A `/goal` or `/workflow` directive: its label range and gutter glyph.
    Directive(std::ops::Range<usize>, &'static str),
}

impl LeadingChip {
    fn range(&self) -> std::ops::Range<usize> {
        match self {
            LeadingChip::Skill(chip) => chip.range.clone(),
            LeadingChip::Directive(range, _) => range.clone(),
        }
    }
}

type ImageOpen = Rc<dyn Fn(&str, &mut Window, &mut gpui::App)>;

/// A skill mention chip's click-through: emits the shell-facing file-open
/// event so the `SKILL.md` lands in the sidebar's file tab.
type SkillOpen = Rc<dyn Fn(&str, &mut Window, &mut gpui::App)>;

/// Where one clickable bubble span leads.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BubbleLinkKind {
    /// An image file mention — the lightbox viewer.
    Image,
    /// A skill mention — the shell's `OpenSkillFile` event.
    SkillFile,
    /// Anything else — an external `file://` open (the legacy chip).
    Url,
}

/// The user bubble's click-through and copy behavior: the image lightbox,
/// the skill file-open event, and the raw-copy map for chip-projected text.
struct BubbleClicks {
    image_open: Option<ImageOpen>,
    skill_open: Option<SkillOpen>,
    copy_map: Option<crate::markdown::selection::CopyMap>,
    selection: Rc<crate::markdown::selection::SelectionSurface>,
}

fn user_bubble_text_with_chip(
    row_id: &SharedString,
    text: SharedString,
    mentions: Arc<Vec<crate::composer::SentMentionSpan>>,
    leading: Option<LeadingChip>,
    theme: &Theme,
    clicks: BubbleClicks,
) -> AnyElement {
    // Split runs at chip boundaries (spans are in order): body text keeps the
    // sans font, mention chips read as inline code, skill chips read in the
    // accent like the composer's. Size/line-height flow from the bubble's
    // div like every text child.
    let body_run = |len: usize| TextRun {
        len,
        font: gpui::font(theme.font_sans.clone()),
        color: theme.text,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let chip_run = |len: usize| TextRun {
        len,
        font: gpui::font(theme.font_mono.clone()),
        color: theme.code_text,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let skill_run = |len: usize| TextRun {
        len,
        font: gpui::Font {
            weight: gpui::FontWeight::MEDIUM,
            ..gpui::font(theme.font_sans.clone())
        },
        color: theme.accent,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let mut runs = Vec::with_capacity(mentions.len() * 2 + 2);
    let mut at = 0;
    if let Some(chip) = &leading {
        let range = chip.range();
        runs.push(match chip {
            LeadingChip::Skill(_) => skill_run(range.len()),
            // White sans ink — the body's own run. The neutral wash and the
            // gutter icon carry the chip's identity (the composer's recipe).
            LeadingChip::Directive(..) => body_run(range.len()),
        });
        at = range.end;
    }
    for span in mentions.iter() {
        if at < span.range.start {
            runs.push(body_run(span.range.start - at));
        }
        if span.is_skill {
            runs.push(skill_run(span.range.len()));
        } else {
            runs.push(chip_run(span.range.len()));
        }
        at = span.range.end;
    }
    if at < text.len() {
        runs.push(body_run(text.len() - at));
    }
    let styled = StyledText::new(text.clone()).with_runs(runs);
    let layout = styled.layout().clone();
    let leading_range = leading.as_ref().map(LeadingChip::range);
    let mut links: Vec<(std::ops::Range<usize>, String, BubbleLinkKind)> = Vec::new();
    if let Some(LeadingChip::Skill(chip)) = &leading
        && let Some(url) = chip.open_url.clone()
    {
        links.push((chip.range.clone(), url, BubbleLinkKind::Url));
    }
    for span in mentions.iter() {
        if span.is_skill {
            links.push((
                span.range.clone(),
                span.path.to_string(),
                BubbleLinkKind::SkillFile,
            ));
        } else if !span.is_dir && crate::images::is_image_path(&span.path) {
            links.push((
                span.range.clone(),
                span.path.to_string(),
                BubbleLinkKind::Image,
            ));
        }
    }
    let text_el = if links.is_empty() {
        styled.into_any_element()
    } else {
        gpui::InteractiveText::new(SharedString::from(format!("{row_id}#links")), styled)
            .on_click(
                links.iter().map(|l| l.0.clone()).collect(),
                move |index, window, cx| {
                    let (_, path, kind) = &links[index];
                    match kind {
                        BubbleLinkKind::Image => {
                            if let Some(open) = &clicks.image_open {
                                open(path, window, cx);
                            }
                        }
                        BubbleLinkKind::SkillFile => {
                            if let Some(open) = &clicks.skill_open {
                                open(path, window, cx);
                            }
                        }
                        BubbleLinkKind::Url => {
                            if let Some(url) = crate::links::safe_external_url(path) {
                                cx.open_url(url);
                            }
                        }
                    }
                },
            )
            .into_any_element()
    };
    let wash = theme.code_wash;
    let skill_wash = theme.accent_wash;
    // The directive chip's neutral fill — white ink, never the skill's
    // accent (the composer's `element_hover`).
    let directive_wash = theme.element_hover;
    let sel_key: SharedString = format!("{row_id}:u").into();
    let sel_theme = theme.clone();
    let underlay = canvas(
        |_, _, _| (),
        move |_, _, window, cx| {
            let paint = |window: &mut Window, range: &std::ops::Range<usize>, color| {
                for rect in render::range_rects(&layout, range, 0.0, 2.0) {
                    window.paint_quad(quad(
                        rect,
                        px(5.0),
                        color,
                        px(0.0),
                        gpui::transparent_black(),
                        BorderStyle::default(),
                    ));
                }
            };
            if let Some(range) = &leading_range {
                let directive_icon = match leading {
                    Some(LeadingChip::Directive(_, icon)) => Some(icon),
                    _ => None,
                };
                paint(
                    window,
                    range,
                    if directive_icon.is_some() {
                        directive_wash
                    } else {
                        skill_wash
                    },
                );
                // The directive chip leads with its glyph — painted in the
                // label's gutter NBSPs, white like the ink (the composer's
                // recipe; the display text is the bare name).
                if let Some(icon_path) = directive_icon
                    && let Some(rect) = render::range_rects(&layout, range, 0.0, 2.0)
                        .first()
                        .copied()
                {
                    let icon = px(14.0);
                    let _ = window.paint_svg(
                        Bounds::new(
                            point(
                                rect.origin.x + px(2.5),
                                rect.origin.y + (rect.size.height - icon) / 2.0,
                            ),
                            size(icon, icon),
                        ),
                        icon_path.into(),
                        None,
                        gpui::TransformationMatrix::unit(),
                        sel_theme.text,
                        cx,
                    );
                }
            }
            for span in mentions.iter() {
                let color = if span.is_skill { skill_wash } else { wash };
                paint(window, &span.range, color);
                // Skill chips lead with the skill identity glyph — the same
                // cube the `/` menu rows show, at text-matching size — inside
                // the label's gutter NBSPs (the display text itself is the
                // bare name — ADR-skill-invocation-is-an-inline-mention).
                if span.is_skill
                    && let Some(rect) = render::range_rects(&layout, &span.range, 0.0, 2.0)
                        .first()
                        .copied()
                {
                    let icon = px(14.0);
                    let _ = window.paint_svg(
                        Bounds::new(
                            point(
                                rect.origin.x + px(2.5),
                                rect.origin.y + (rect.size.height - icon) / 2.0,
                            ),
                            size(icon, icon),
                        ),
                        crate::icons::CUBE.into(),
                        None,
                        gpui::TransformationMatrix::unit(),
                        sel_theme.accent,
                        cx,
                    );
                }
            }
            clicks.selection.paint(
                sel_key.clone(),
                text.clone(),
                &layout,
                clicks.copy_map.clone(),
                sel_theme.selection,
                window,
                cx,
            );
        },
    )
    .absolute()
    .size_full();
    div()
        .relative()
        // Selectable text reads as such on hover (mention/skill chips keep
        // their own cursor via their interactive elements).
        .cursor(CursorStyle::IBeam)
        .child(underlay)
        .child(text_el)
        .into_any_element()
}

/// The `/goal` arming inside the user bubble: the white `goal` chip at the
/// head of the text flow (icon gutter + bare name over NBSP pads — the
/// composer's own projection, never the accent), then the objective. The
/// arming marker itself never reaches the bubble (`model.rs` strips it), and
/// no pill rides above it — the chip IS the provenance.
fn render_user_directive(
    row_id: &SharedString,
    directive: DirectiveChip,
    text: SharedString,
    mentions: Arc<Vec<crate::composer::SentMentionSpan>>,
    theme: &Theme,
    clicks: BubbleClicks,
) -> AnyElement {
    // The composer's chip layout: one side pad + a four-NBSP icon gutter +
    // the bare name + the trailing pad. NBSPs only — every chip character
    // must exist in Geist (exotic whitespace collapsed a chip once already).
    let label = format!(
        "\u{00A0}\u{00A0}\u{00A0}\u{00A0}\u{00A0}{}\u{00A0}",
        directive.label()
    );
    let chip = LeadingChip::Directive(0..label.len(), directive.icon());
    let (full, mentions) = if text.is_empty() {
        (label, Vec::new())
    } else {
        // Mention spans are in display-byte terms; the composed prefix shifts
        // them by the label plus the joining space.
        let offset = label.len() + 1;
        let shifted = mentions
            .iter()
            .map(|span| crate::composer::SentMentionSpan {
                range: span.range.start + offset..span.range.end + offset,
                ..span.clone()
            })
            .collect();
        (format!("{label} {text}"), shifted)
    };
    user_bubble_text_with_chip(
        row_id,
        SharedString::from(full),
        Arc::new(mentions),
        Some(chip),
        theme,
        clicks,
    )
}

/// A quiet transcript error toast: neutral chrome, a compact summary, and
/// explicit access to the untouched diagnostic plus any persisted transport
/// details and a Copy button.
fn error_chip(
    row_id: &SharedString,
    message: SharedString,
    details: Option<&serde_json::Value>,
    details_open: bool,
    copied: bool,
    theme: &Theme,
    cx: &mut Context<Transcript>,
) -> AnyElement {
    let (summary, detail) = error_copy(message.as_ref(), details);
    let toggle_id = row_id.clone();
    let details_action = div()
        .id(SharedString::from(format!("error-details-{row_id}")))
        .debug_selector(|| "error-details-toggle".into())
        .flex_none()
        .h(px(24.0))
        .px(px(6.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(6.0))
        .cursor_pointer()
        .hover(|el| el.bg(theme.ink(0.06)))
        .text_size(crate::typography::ui_rems(12.0))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(theme.text)
        .whitespace_nowrap()
        .child(if details_open {
            t!("conversation_transcript.error.hide_details")
        } else {
            t!("conversation_transcript.error.details")
        })
        .on_click(cx.listener(move |this, _, _, cx| {
            cx.stop_propagation();
            let fold = this.folds.entry(toggle_id.clone()).or_default();
            fold.open = Some(!fold.open.unwrap_or(false));
            this.remeasure_row(&toggle_id);
            cx.notify();
        }));

    let row = div()
        .debug_selector(|| "error-toast-row".into())
        .flex_none()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .child(
            crate::icons::icon(crate::icons::DANGER_CIRCLE)
                .flex_none()
                .size(px(16.0))
                .text_color(theme.danger),
        )
        .child(
            div()
                .min_w_0()
                .flex_1()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .debug_selector(|| "error-summary".into())
                        .flex_none()
                        .whitespace_nowrap()
                        .text_size(crate::typography::ui_rems(13.0))
                        .line_height(px(18.0))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child(SharedString::from(summary)),
                )
                .child(
                    div()
                        .debug_selector(|| "error-detail".into())
                        .min_w_0()
                        .flex_1()
                        .text_size(crate::typography::ui_rems(12.0))
                        .line_height(px(16.0))
                        .text_color(theme.text_muted)
                        .line_clamp(1)
                        .child(SharedString::from(detail)),
                ),
        )
        .child(details_action);
    let raw_details = details_open.then(|| {
        let payload = format_error_details(message.as_ref(), details);
        error_details_block(row_id, SharedString::from(payload), copied, theme, cx)
    });

    div()
        .py(px(4.0))
        .w_full()
        .flex()
        .justify_start()
        .child(
            div()
                .debug_selector(|| "error-toast".into())
                .min_h(px(36.0))
                // Full column width — a narrow toast read as a stray chip
                // beside dead space (user report).
                .w_full()
                .flex()
                .flex_col()
                .when(details_open, |el| el.items_start().gap(px(8.0)))
                .when(!details_open, |el| el.justify_center())
                .overflow_hidden()
                .rounded(px(Theme::PANEL_RADIUS))
                .border_1()
                .border_color(theme.border)
                .bg(theme.surface_card)
                .px(px(12.0))
                .py(px(6.0))
                .child(row)
                .children(raw_details),
        )
        .into_any_element()
}

fn error_details_block(
    row_id: &SharedString,
    payload: SharedString,
    copied: bool,
    theme: &Theme,
    cx: &mut Context<Transcript>,
) -> gpui::Div {
    let copy_id = row_id.clone();
    let copy_payload = payload.clone();
    let copy_button = div()
        .id(SharedString::from(format!("error-copy-{row_id}")))
        .debug_selector(|| "error-copy-button".into())
        .flex_none()
        .h(px(22.0))
        .px(px(8.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(6.0))
        .cursor_pointer()
        .hover(|el| el.bg(theme.ink(0.06)))
        .text_size(crate::typography::ui_rems(11.0))
        .font_family(theme.font_sans.clone())
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(if copied {
            theme.accent
        } else {
            theme.text_muted
        })
        .whitespace_nowrap()
        .child(if copied {
            t!("conversation_transcript.common.copied")
        } else {
            t!("conversation_transcript.common.copy")
        })
        .on_click(cx.listener(move |this, _, _, cx| {
            cx.stop_propagation();
            cx.write_to_clipboard(ClipboardItem::new_string(copy_payload.to_string()));
            this.copied_error = Some(copy_id.clone());
            this.copied_error_clear = Some(cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(1200))
                    .await;
                this.update(cx, |this, cx| {
                    this.copied_error = None;
                    this.copied_error_clear = None;
                    cx.notify();
                })
                .ok();
            }));
            cx.notify();
        }));
    div()
        .debug_selector(|| "error-details".into())
        .flex_none()
        .w_full()
        .min_w_0()
        .flex()
        .flex_row()
        .items_start()
        .gap(px(8.0))
        .rounded(px(Theme::CONTROL_RADIUS))
        .bg(theme.band)
        .px(px(12.0))
        .py(px(10.0))
        .font_family(theme.font_mono.clone())
        .text_size(crate::typography::ui_rems(11.0))
        .line_height(px(18.0))
        .text_color(theme.text_muted)
        .child(div().flex_1().min_w_0().child(payload))
        .child(copy_button)
}

fn error_copy(message: &str, details: Option<&serde_json::Value>) -> (String, String) {
    if let Some(ms) = provider_idle_timeout_ms(message) {
        let detail = if ms % 60_000 == 0 {
            let count = ms / 60_000;
            if count == 1 {
                t!(
                    "conversation_transcript.error.no_response_minutes.one",
                    count = count
                )
            } else {
                t!(
                    "conversation_transcript.error.no_response_minutes.other",
                    count = count
                )
            }
        } else if ms % 1_000 == 0 {
            let count = ms / 1_000;
            if count == 1 {
                t!(
                    "conversation_transcript.error.no_response_seconds.one",
                    count = count
                )
            } else {
                t!(
                    "conversation_transcript.error.no_response_seconds.other",
                    count = count
                )
            }
        } else if ms == 1 {
            t!(
                "conversation_transcript.error.no_response_milliseconds.one",
                count = ms
            )
        } else {
            t!(
                "conversation_transcript.error.no_response_milliseconds.other",
                count = ms
            )
        };
        return (
            t!("conversation_transcript.error.provider_timed_out").into_owned(),
            detail.into_owned(),
        );
    }
    let mut detail = holt_proto::view::single_line(&provider_error_summary(message));
    if let Some(cause) = primary_diagnostic_cause(details)
        && !detail.contains(&cause)
    {
        detail = format!("{detail} · {cause}");
    }
    (
        t!("conversation_transcript.common.error").into_owned(),
        detail,
    )
}

fn primary_diagnostic_cause(details: Option<&serde_json::Value>) -> Option<String> {
    let diagnostics = details?.get("diagnostics")?.as_array()?;
    for item in diagnostics {
        if let Some(cause) = item
            .pointer("/details/causeChain/0")
            .and_then(serde_json::Value::as_str)
            .map(holt_proto::view::single_line)
            .filter(|cause| !cause.is_empty())
        {
            return Some(cause);
        }
    }
    None
}

fn format_error_details(message: &str, details: Option<&serde_json::Value>) -> String {
    let base = provider_error_payload(message);
    let Some(details) = details else {
        return base;
    };
    let mut lines = vec![base];
    if let Some(diagnostics) = details
        .get("diagnostics")
        .and_then(serde_json::Value::as_array)
    {
        for item in diagnostics {
            let kind = item
                .get("kind")
                .or_else(|| item.get("type"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("diagnostic");
            if kind == "http_transport_error"
                && let Some(info) = item.get("details")
            {
                if let Some(chain) = info.get("causeChain").and_then(serde_json::Value::as_array) {
                    let causes: Vec<&str> = chain
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .filter(|entry| !entry.is_empty())
                        .collect();
                    if !causes.is_empty() {
                        lines.push(format!("cause: {}", causes.join(" -> ")));
                    }
                }
                if let Some(flags) = info.get("flags").and_then(serde_json::Value::as_array) {
                    let labels: Vec<&str> = flags
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .filter(|entry| !entry.is_empty())
                        .collect();
                    if !labels.is_empty() {
                        lines.push(format!("flags: {}", labels.join(", ")));
                    }
                }
                let request_parts = [
                    info.get("phase")
                        .and_then(serde_json::Value::as_str)
                        .map(|phase| format!("phase={phase}")),
                    info.get("method")
                        .and_then(serde_json::Value::as_str)
                        .map(|method| format!("method={method}")),
                    info.get("endpoint")
                        .and_then(serde_json::Value::as_str)
                        .map(|endpoint| format!("endpoint={endpoint}")),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>();
                if !request_parts.is_empty() {
                    lines.push(format!("request: {}", request_parts.join(" ")));
                }
                let response_parts = [
                    info.get("status")
                        .and_then(serde_json::Value::as_u64)
                        .map(|status| format!("status={status}")),
                    info.get("contentType")
                        .and_then(serde_json::Value::as_str)
                        .map(|value| format!("content-type={value}")),
                    info.get("contentEncoding")
                        .and_then(serde_json::Value::as_str)
                        .map(|value| format!("content-encoding={value}")),
                    info.get("transferEncoding")
                        .and_then(serde_json::Value::as_str)
                        .map(|value| format!("transfer-encoding={value}")),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>();
                if !response_parts.is_empty() {
                    lines.push(format!("response: {}", response_parts.join(" ")));
                }
                if let Some(request_id) = info.get("requestId").and_then(serde_json::Value::as_str)
                {
                    lines.push(format!("request_id: {request_id}"));
                }
                let progress_parts = [
                    info.get("bytesReceived")
                        .and_then(serde_json::Value::as_u64)
                        .map(|value| format!("bytes={value}")),
                    info.get("sseEventsReceived")
                        .and_then(serde_json::Value::as_u64)
                        .map(|value| format!("sse_events={value}")),
                    info.get("elapsedMs")
                        .and_then(serde_json::Value::as_u64)
                        .map(|value| format!("elapsed_ms={value}")),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>();
                if !progress_parts.is_empty() {
                    lines.push(format!("progress: {}", progress_parts.join(" ")));
                }
            } else if let Ok(pretty) = serde_json::to_string_pretty(item) {
                lines.push(format!("{kind}:\n{pretty}"));
            }
        }
    }
    let context_parts = [
        details
            .get("provider")
            .and_then(serde_json::Value::as_str)
            .map(|value| format!("provider={value}")),
        details
            .get("model")
            .and_then(serde_json::Value::as_str)
            .map(|value| format!("model={value}")),
        details
            .get("api")
            .and_then(serde_json::Value::as_str)
            .map(|value| format!("api={value}")),
        details
            .get("stopReason")
            .and_then(serde_json::Value::as_str)
            .map(|value| format!("stop_reason={value}")),
        details
            .get("rawStopReason")
            .and_then(serde_json::Value::as_str)
            .map(|value| format!("raw_stop_reason={value}")),
        details
            .get("responseId")
            .and_then(serde_json::Value::as_str)
            .map(|value| format!("response_id={value}")),
        details
            .get("responseModel")
            .and_then(serde_json::Value::as_str)
            .map(|value| format!("response_model={value}")),
        details
            .get("timestamp")
            .and_then(serde_json::Value::as_i64)
            .map(|value| format!("timestamp={value}")),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();
    if !context_parts.is_empty() {
        lines.push(format!("context: {}", context_parts.join(" ")));
    }
    lines.join("\n")
}

fn provider_idle_timeout_ms(message: &str) -> Option<u64> {
    message
        .strip_prefix("The provider stopped responding: no event arrived for ")?
        .strip_suffix(", so the request was closed")?
        .strip_suffix(" ms")?
        .parse()
        .ok()
}

/// The transcript retry banner (WatchTurnRetry): the streaming entry's
/// provider request hit a transient failure and is backing off. The ring and
/// seconds both read the notice's deadline; View details keeps the raw
/// provider payload one click away without letting it dominate the transcript.
#[expect(clippy::too_many_arguments)]
fn retry_chip(
    row_id: &SharedString,
    attempt: u32,
    max_retries: u32,
    delay_ms: u64,
    retry_at_ms: i64,
    error: SharedString,
    // The chat and the one backoff this chip announces: Retry now names
    // both, so the engine wakes the sleep on screen and no later one.
    retry_now: Option<(String, u64)>,
    details_open: bool,
    theme: &Theme,
    cx: &mut Context<Transcript>,
) -> AnyElement {
    let now_ms = chrono::Utc::now().timestamp_millis();
    let secs = remaining_retry_secs(retry_at_ms, now_ms);
    let remaining = remaining_retry_fraction(retry_at_ms, delay_ms, now_ms);
    let accent = theme.accent;
    let countdown = div()
        .debug_selector(|| "retry-countdown".into())
        .relative()
        .flex_none()
        .size(px(36.0))
        .flex()
        .items_center()
        .justify_center()
        .child(
            crate::loaders::progress_ring(remaining, 36.0, 3.0, theme.border_strong, accent)
                .absolute()
                .inset_0(),
        )
        .child(
            div()
                .text_size(crate::typography::ui_rems(12.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(accent)
                .child(SharedString::from(
                    t!("conversation_transcript.retry.seconds", secs = secs).into_owned(),
                )),
        );

    let toggle_id = row_id.clone();
    let details_toggle = div()
        .id(SharedString::from(format!("retry-details-{row_id}")))
        .debug_selector(|| "retry-details-toggle".into())
        .flex_none()
        .h(px(16.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .cursor_pointer()
        .child(
            div()
                .text_size(crate::typography::ui_rems(12.0))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(accent)
                .child(if details_open {
                    t!("conversation_transcript.retry.hide_details")
                } else {
                    t!("conversation_transcript.retry.view_details")
                }),
        )
        .child(
            crate::icons::icon(if details_open {
                crate::icons::ALT_ARROW_UP
            } else {
                crate::icons::ALT_ARROW_DOWN
            })
            .flex_none()
            .size(px(12.0))
            .text_color(theme.text_faint),
        )
        .on_click(cx.listener(move |this, _, _, cx| {
            cx.stop_propagation();
            let fold = this.folds.entry(toggle_id.clone()).or_default();
            fold.open = Some(!fold.open.unwrap_or(false));
            this.remeasure_row(&toggle_id);
            cx.notify();
        }));

    let summary = SharedString::from(provider_error_summary(error.as_ref()));
    let title = div()
        .flex_1()
        .min_w_0()
        .truncate()
        .text_size(crate::typography::ui_rems(14.0))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(accent)
        .whitespace_nowrap()
        .child(SharedString::from(
            t!(
                "conversation_transcript.retry.label",
                attempt = attempt,
                max = max_retries
            )
            .into_owned(),
        ));
    let status = div()
        .min_w_0()
        .flex_1()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .min_w_0()
                .child(title)
                .child(details_toggle),
        )
        .child(
            div()
                .debug_selector(|| "retry-error-summary".into())
                .w_full()
                .min_w_0()
                .text_size(crate::typography::ui_rems(12.0))
                .line_height(px(17.0))
                .text_color(theme.text_faint)
                .line_clamp(1)
                .child(summary),
        );

    let retry_now = retry_now.map(|(chat_id, retry_id)| {
        div()
            .id(SharedString::from(format!("retry-now-{row_id}")))
            .debug_selector(|| "retry-now".into())
            .flex_none()
            .h(px(32.0))
            .px(px(14.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(8.0))
            .bg(accent)
            .text_size(crate::typography::ui_rems(12.5))
            .font_weight(gpui::FontWeight::MEDIUM)
            .text_color(theme.on_accent)
            .whitespace_nowrap()
            .cursor_pointer()
            .hover(|el| el.bg(theme.accent_strong))
            .child(t!("conversation_transcript.retry.now"))
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.stop_propagation();
                cx.emit(super::TranscriptEvent::RetryTurnNow {
                    chat_id: chat_id.clone(),
                    retry_id,
                });
            }))
    });

    let banner_row = div()
        .debug_selector(|| "retry-banner-row".into())
        .flex_none()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(16.0))
        .child(countdown)
        .child(status)
        .children(retry_now);
    let raw_payload = details_open.then(|| {
        payload_block(
            "retry-error-details",
            SharedString::from(provider_error_payload(error.as_ref())),
            theme,
        )
    });

    div()
        .py(px(4.0))
        .w_full()
        .child(
            div()
                .debug_selector(|| "retry-banner".into())
                .min_h(px(64.0))
                .w_full()
                .flex()
                .flex_col()
                .when(details_open, |el| el.items_start().gap(px(10.0)))
                .when(!details_open, |el| el.justify_center())
                .overflow_hidden()
                .rounded(px(Theme::PANEL_RADIUS))
                .border_1()
                .border_color(theme.border_strong)
                .bg(theme.surface_card)
                .px(px(20.0))
                .py(px(10.0))
                .child(banner_row)
                .children(raw_payload),
        )
        .into_any_element()
}

/// Compact the common `"429 {\"error\":{\"message\":…}}"` provider shape
/// for the collapsed banner. The full string stays available in Details.
fn provider_error_summary(error: &str) -> String {
    let Some(json_start) = error.find(['{', '[']) else {
        return error.to_string();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&error[json_start..]) else {
        return error.to_string();
    };
    let message = value
        .pointer("/error/message")
        .or_else(|| value.get("message"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|message| !message.is_empty());
    let Some(message) = message else {
        return error.to_string();
    };
    let prefix = error[..json_start].trim().trim_end_matches(':').trim();
    if prefix.is_empty() {
        message.to_string()
    } else {
        format!("{prefix} · {message}")
    }
}

fn provider_error_payload(error: &str) -> String {
    let Some(json_start) = error.find(['{', '[']) else {
        return error.to_string();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&error[json_start..]) else {
        return error.to_string();
    };
    serde_json::to_string_pretty(&value).unwrap_or_else(|_| error.to_string())
}

/// The raw provider payload behind a Details toggle — the one chrome shared
/// by the error toast's and the retry banner's expanded block: full-width
/// mono copy on the quiet band, the small control radius.
fn payload_block(selector: &'static str, payload: SharedString, theme: &Theme) -> gpui::Div {
    div()
        .debug_selector(move || selector.into())
        .flex_none()
        .w_full()
        .min_w_0()
        .rounded(px(Theme::CONTROL_RADIUS))
        .bg(theme.band)
        .px(px(12.0))
        .py(px(10.0))
        .font_family(theme.font_mono.clone())
        .text_size(crate::typography::ui_rems(11.0))
        .line_height(px(18.0))
        .text_color(theme.text_muted)
        .child(payload)
}

/// Fraction of the current backoff still remaining, for the countdown ring.
fn remaining_retry_fraction(retry_at_ms: i64, delay_ms: u64, now_ms: i64) -> f32 {
    if delay_ms == 0 {
        return 0.0;
    }
    (retry_at_ms.saturating_sub(now_ms).max(0) as f64 / delay_ms as f64).clamp(0.0, 1.0) as f32
}

/// The seconds a retry chip shows: the engine-stamped `retry_at_ms` against
/// the wall clock, so the label counts down instead of naming the attempt's
/// total backoff. Rounds up and floors at 1 — a live banner never reads
/// "0s" while the retry is already firing.
fn remaining_retry_secs(retry_at_ms: i64, now_ms: i64) -> u64 {
    let remaining_ms = (retry_at_ms - now_ms).max(0) as u64;
    remaining_ms.div_ceil(1000).max(1)
}

/// The transcript notice row (ADR-history-is-a-separate-persisted-record): a quiet full-width line of
/// housekeeping prose — the legacy-chat and damaged-History notices.
/// Deliberately quieter than a message (no bubble, 12px muted text, a
/// faint info glyph) and distinct from an error (neutral ink, no red,
/// no border): it states where the model's memory begins, it does not
/// report a failure. The text wraps — the damaged-file reason can be long.
fn notice_row(message: SharedString, theme: &Theme) -> AnyElement {
    div()
        .py(px(4.0))
        .w_full()
        .flex()
        .items_start()
        .gap(px(6.0))
        .text_size(px(12.0))
        .child(
            crate::icons::icon(crate::icons::INFO_CIRCLE)
                .size(px(12.0))
                .flex_none()
                .mt(px(3.0))
                .text_color(theme.text_muted.opacity(0.55)),
        )
        .child(
            div()
                .min_w_0()
                .flex_1()
                .line_height(px(17.0))
                .text_color(theme.text_muted.opacity(0.9))
                .child(message),
        )
        .into_any_element()
}

impl Transcript {
    /// A workflow run's own row: glyph, "Workflow", the run's name, its
    /// lifecycle and spend, and — while it runs, in the main chat — Stop.
    fn render_workflow_row(
        &mut self,
        call_id: &SharedString,
        name: &SharedString,
        status: Option<SubagentStatus>,
        tokens: Option<u64>,
        graph: Option<&Arc<crate::workflow_graph::WorkflowGraph>>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::of(cx).clone();
        let running = matches!(status, Some(SubagentStatus::Running));
        let state = match status {
            Some(SubagentStatus::Running) => Some(t!("conversation_transcript.workflow.running")),
            Some(SubagentStatus::Done) => Some(t!("conversation_transcript.workflow.done")),
            Some(SubagentStatus::Failed) => Some(t!("conversation_transcript.workflow.failed")),
            Some(SubagentStatus::Cancelled) => {
                Some(t!("conversation_transcript.workflow.cancelled"))
            }
            None => None,
        };
        let mut detail: Vec<String> = state.into_iter().map(|s| s.into_owned()).collect();
        if let Some(tokens) = tokens.filter(|t| *t > 0) {
            detail.push(
                t!(
                    "conversation_transcript.tool.tokens",
                    count = crate::token_display::compact_tokens(tokens)
                )
                .into_owned(),
            );
        }
        let stop = (running && self.doc_override.is_none() && self.chat_id.is_some()).then(|| {
            let call_id = call_id.to_string();
            // Two-step stop (issue #77): the first click arms (danger
            // dress), the second inside the window stops the run.
            let now = std::time::Instant::now();
            let armed = self.workflow_stop_arm.as_ref().is_some_and(|(armed, at)| {
                armed == &call_id
                    && now.duration_since(*at).as_millis() as u64 <= Self::WORKFLOW_STOP_ARM_MS
            });
            let hint: SharedString = t!(if armed {
                "conversation_transcript.workflow.stop_confirm"
            } else {
                "conversation_transcript.workflow.stop"
            })
            .into();
            let icon_color = if armed {
                theme.danger
            } else {
                theme.text_muted
            };
            div()
                .id(SharedString::from(format!("workflow-stop-{call_id}")))
                .debug_selector(|| "workflow-stop".to_string())
                .flex_none()
                .size(px(20.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(4.0))
                .cursor_pointer()
                .hover(|s| s.bg(crate::theme::ink(0.06)))
                .when(armed, |el| el.bg(theme.danger.opacity(0.12)))
                .tooltip(move |_, cx| cx.new(|_| crate::popover::TextTooltip(hint.clone())).into())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.arm_or_stop_workflow(call_id.clone(), cx);
                }))
                .child(
                    crate::icons::icon(crate::icons::STOP)
                        .size(px(12.0))
                        .text_color(icon_color),
                )
        });
        let graph = graph.map(|graph| self.render_workflow_graph(call_id, graph, false, cx));
        let header = div()
            .h(px(CHIP_HEIGHT))
            .px(px(4.0))
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .text_size(px(12.0))
            .font_family(theme.font_sans_fixed.clone())
            .debug_selector(|| "workflow-row".to_string())
            .child(
                crate::icons::icon(crate::icons::WIDGET)
                    .size(px(14.0))
                    .flex_none()
                    .text_color(theme.text_muted),
            )
            .child(
                div()
                    .flex_none()
                    .text_color(theme.text)
                    .child(SharedString::from(t!(
                        "conversation_transcript.workflow.label"
                    ))),
            )
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(theme.text_muted)
                    .child(name.clone()),
            )
            .when(!detail.is_empty(), |row| {
                row.child(
                    div()
                        .flex_none()
                        .text_size(px(11.0))
                        .text_color(theme.text_faint)
                        .child(SharedString::from(detail.join(" · "))),
                )
            })
            .child(div().flex_1())
            .children(stop);
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(header)
            .when_some(graph, |row, graph| row.child(graph))
            .into_any_element()
    }

    /// A workflow run's canvas, inline under its row or (`expanded`) filling
    /// the transcript-covering overlay. Both share the run's viewport.
    fn render_workflow_graph(
        &mut self,
        call_id: &SharedString,
        graph: &Arc<crate::workflow_graph::WorkflowGraph>,
        expanded: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::of(cx).clone();
        let viewport = self
            .workflow_graph_viewports
            .get(call_id)
            .copied()
            .unwrap_or_default();
        let entity = cx.weak_entity();
        let graph_id = call_id.clone();
        let on_zoom = Rc::new(
            move |factor: f32, _window: &mut Window, cx: &mut gpui::App| {
                entity
                    .update(cx, |this, cx| {
                        let viewport = this
                            .workflow_graph_viewports
                            .entry(graph_id.clone())
                            .or_default();
                        viewport.zoom = (viewport.zoom * factor).clamp(
                            crate::workflow_graph::ZOOM_MIN,
                            crate::workflow_graph::ZOOM_MAX,
                        );
                        if (viewport.zoom - 1.0).abs() < 0.001 {
                            viewport.zoom = 1.0;
                        }
                        cx.notify();
                    })
                    .ok();
            },
        );
        let pan_entity = cx.weak_entity();
        let pan_id = call_id.clone();
        let on_pan = Rc::new(
            move |event: crate::workflow_graph::CanvasPanEvent, cx: &mut gpui::App| {
                pan_entity
                    .update(cx, |this, cx| {
                        use crate::workflow_graph::CanvasPanEvent;
                        match event {
                            CanvasPanEvent::Start(position) => {
                                this.workflow_graph_drag =
                                    Some(crate::workflow_graph::WorkflowGraphDrag {
                                        call_id: pan_id.clone(),
                                        last_position: position,
                                    });
                                cx.notify();
                            }
                            CanvasPanEvent::Move(position) => {
                                let delta = this.workflow_graph_drag.as_mut().and_then(|drag| {
                                    if drag.call_id != pan_id {
                                        return None;
                                    }
                                    let delta = (
                                        f32::from(position.x - drag.last_position.x),
                                        f32::from(position.y - drag.last_position.y),
                                    );
                                    drag.last_position = position;
                                    Some(delta)
                                });
                                if let Some((dx, dy)) = delta {
                                    let viewport = this
                                        .workflow_graph_viewports
                                        .entry(pan_id.clone())
                                        .or_default();
                                    viewport.pan_x += dx;
                                    viewport.pan_y += dy;
                                    cx.notify();
                                }
                            }
                            CanvasPanEvent::End => {
                                if this
                                    .workflow_graph_drag
                                    .as_ref()
                                    .is_some_and(|drag| drag.call_id == pan_id)
                                {
                                    this.workflow_graph_drag = None;
                                    cx.notify();
                                }
                            }
                            CanvasPanEvent::Reset => {
                                let default = crate::workflow_graph::WorkflowViewport::default();
                                let viewport = this
                                    .workflow_graph_viewports
                                    .entry(pan_id.clone())
                                    .or_default();
                                viewport.pan_x = default.pan_x;
                                viewport.pan_y = default.pan_y;
                                cx.notify();
                            }
                        }
                    })
                    .ok();
            },
        );
        let expand_entity = cx.weak_entity();
        let expand_id = call_id.clone();
        let on_expand = Rc::new(move |cx: &mut gpui::App| {
            expand_entity
                .update(cx, |this, cx| {
                    this.workflow_graph_expanded = (!expanded).then(|| expand_id.clone());
                    cx.notify();
                })
                .ok();
        });
        let toggle_entity = cx.weak_entity();
        let toggle_id = call_id.clone();
        let on_toggle_step = Rc::new(move |step: SharedString, cx: &mut gpui::App| {
            toggle_entity
                .update(cx, |this, cx| {
                    let open = this
                        .workflow_open_steps
                        .entry(toggle_id.clone())
                        .or_default();
                    if let Some(at) = open.iter().position(|id| *id == step) {
                        open.remove(at);
                    } else {
                        open.push(step);
                    }
                    cx.notify();
                })
                .ok();
        });
        let open_steps = self
            .workflow_open_steps
            .get(call_id)
            .cloned()
            .unwrap_or_default();
        let dragging = self
            .workflow_graph_drag
            .as_ref()
            .is_some_and(|drag| drag.call_id == *call_id);
        let identities = graph
            .nodes()
            .iter()
            .map(|node| {
                self.agent_identities
                    .identity_for(Some(node.call_id.as_ref()), node.subagent_ref.as_deref())
            })
            .collect::<Vec<_>>();
        let graph_for_open = Some(graph.clone());
        let chat_id = self.chat_id.clone().unwrap_or_default();
        let open_entity = cx.weak_entity();
        let on_open = Rc::new(move |ix: usize, _window: &mut Window, cx: &mut gpui::App| {
            let Some(node) = graph_for_open.as_ref().and_then(|graph| graph.node(ix)) else {
                return;
            };
            let Some(doc_id) = node.subagent_ref.clone() else {
                return;
            };
            let event = TranscriptEvent::OpenSubagent {
                chat_id: chat_id.clone(),
                doc_id: doc_id.to_string(),
                title: node.label.clone(),
                frozen: matches!(
                    node.status,
                    Some(SubagentStatus::Done)
                        | Some(SubagentStatus::Failed)
                        | Some(SubagentStatus::Cancelled)
                ),
            };
            open_entity.update(cx, move |_, cx| cx.emit(event)).ok();
        });
        crate::workflow_graph::render_workflow_graph(
            call_id,
            graph,
            viewport,
            &theme,
            crate::workflow_graph::GraphInteraction {
                identities,
                on_open,
                on_zoom,
                on_pan,
                on_expand,
                dragging,
                expanded,
                open_steps,
                on_toggle_step,
                view: cx.entity_id(),
            },
            cx,
        )
    }

    /// The expanded workflow canvas: everything between the titlebar and the
    /// composer stack, until collapsed.
    fn render_expanded_workflow(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let expanded = self.workflow_graph_expanded.clone()?;
        let Some(graph) = self.rows.iter().find_map(|row| match &row.kind {
            RowKind::Workflow {
                call_id,
                graph: Some(graph),
                ..
            } if *call_id == expanded => Some(graph.clone()),
            _ => None,
        }) else {
            self.workflow_graph_expanded = None;
            return None;
        };
        let theme = Theme::of(cx).clone();
        let top = if self.doc_override.is_some() {
            0.0
        } else {
            Theme::chrome_top_inset()
        };
        let graph = self.render_workflow_graph(&expanded, &graph, true, cx);
        Some(
            div()
                .id("workflow-expanded")
                .debug_selector(|| "workflow-expanded".to_string())
                .occlude()
                .absolute()
                .inset_0()
                .pt(px(top))
                .pb(px(self.bottom_clearance))
                .bg(theme.bg)
                .flex()
                .flex_col()
                .child(graph)
                .into_any_element(),
        )
    }
}

/// The hover strip's timestamp label.
fn footer_timestamp(ms: i64, theme: &Theme) -> gpui::Div {
    div()
        .text_size(crate::typography::ui_rems(12.0))
        .text_color(theme.text_muted.opacity(0.55))
        .child(SharedString::from(format_timestamp(ms, &chrono::Local)))
}

impl Transcript {
    /// The hover strip's copy action for `entry_id`'s message.
    fn footer_copy_button(
        &self,
        entry_id: SharedString,
        text: SharedString,
        copied: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let fade_key = format!("copy-message-hover-{entry_id}");
        div()
            .id(SharedString::from(format!("copy-message-{entry_id}")))
            .size(px(20.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(Theme::CONTROL_RADIUS))
            .cursor_pointer()
            // Same quiet icon-button treatment as the copy action over
            // transcript code blocks.
            .bg(motion::hover_blend(
                &fade_key,
                gpui::transparent_black(),
                crate::theme::ink(0.08),
            ))
            .on_hover(motion::hover_listener(fade_key))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.copy_message(entry_id.clone(), text.clone(), cx)
            }))
            .child(
                crate::icons::icon(if copied {
                    crate::icons::CHECK
                } else {
                    crate::icons::COPY
                })
                .size(px(14.0))
                .text_color(theme.text_muted),
            )
    }

    /// A loop row's inline footer: the copy action of the previous reply
    /// whose strip it took over (`hand_footers_to_goal_rounds`), lit by
    /// hovering either that reply or the row itself. No timestamp — the row
    /// is a process marker, not a message. `None` when there is nothing to
    /// copy.
    fn goal_round_footer(
        &self,
        row: &Row,
        owner: Option<&SharedString>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let owner = owner?.clone();
        let text = row.copy_text.clone()?;
        let lit = self
            .hovered_entry
            .as_ref()
            .is_some_and(|(_, entry)| entry == &owner || entry == &row.entry_id);
        if !lit {
            return None;
        }
        let copied = self.copied_message.as_ref() == Some(&owner);
        let copy = self.footer_copy_button(owner, text, copied, theme, cx);
        Some(
            motion::fade_quick(SharedString::from(format!("meta-{}", row.id)), copy)
                .into_any_element(),
        )
    }
}

/// The goal loop's lifecycle row (ADR-goal-mode-verified-loop-at-turn-settle): the goal card's settled form
/// landed in the transcript — the question chip's passive band. The glyph
/// says which transition it was (achieved, blocked, paused, cleared), so a
/// pause never reads as the arc's end; a blocked row tints the warning.
/// Wraps rather than truncates — the reason after the dash is the point.
fn goal_end_row(message: SharedString, event: holt_proto::GoalEvent, theme: &Theme) -> AnyElement {
    let (icon, tint) = goal_band_glyph(event, theme);
    div()
        .py(px(4.0))
        .w_full()
        .child(
            div()
                .min_h(px(28.0))
                .w_full()
                .flex()
                .items_start()
                .gap(px(8.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(crate::theme::hairline(0.08))
                .bg(crate::theme::ink(0.045))
                .px(px(6.0))
                .py(px(4.0))
                .text_size(px(12.0))
                .line_height(px(18.0))
                .child(
                    div()
                        .flex_none()
                        .size(px(18.0))
                        .rounded(px(5.0))
                        .bg(crate::theme::ink(0.09))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(crate::icons::icon(icon).size(px(11.0)).text_color(tint)),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .text_color(theme.text_muted.opacity(0.9))
                        .child(message),
                ),
        )
        .into_any_element()
}

/// The band's glyph and tint, from the notice's transition tag.
fn goal_band_glyph(event: holt_proto::GoalEvent, theme: &Theme) -> (&'static str, gpui::Hsla) {
    match event {
        holt_proto::GoalEvent::Achieved => (
            crate::icons::CHECK,
            crate::theme::AccentColor::Green.primary(theme.appearance),
        ),
        holt_proto::GoalEvent::Blocked => (
            crate::icons::DANGER_TRIANGLE,
            crate::theme::AccentColor::Orange.primary(theme.appearance),
        ),
        holt_proto::GoalEvent::Paused => (crate::icons::PAUSE, theme.text_muted),
        holt_proto::GoalEvent::Cleared => (crate::icons::CLOSE_CIRCLE, theme.text_muted),
    }
}

/// A passive one-line chip marking a question the agent asked — the
/// interactive controls live in the composer (chat-view.tsx `InputChip`):
/// 34px row, `rounded-[10px] border-white/[0.08] bg-white/[0.045] px-2
/// text-[12px]`, a 20px `bg-white/[0.09]` icon tile with a 12px
/// ChatRoundLine, the medium "Question" label, then the truncating value —
/// the first question's header once resolved, "Awaiting your answer…" while
/// pending. Neutral tones throughout; resolution never recolors the chip.
fn input_chip(header: SharedString, resolved: bool, theme: &Theme) -> AnyElement {
    let value: SharedString = if resolved {
        header
    } else {
        t!("conversation_transcript.question.awaiting").into()
    };
    div()
        .py(px(4.0))
        .w_full()
        .child(
            div()
                .h(px(34.0))
                .w_full()
                .flex()
                .items_center()
                .gap(px(8.0))
                .overflow_hidden()
                .rounded(px(10.0))
                .border_1()
                .border_color(crate::theme::hairline(0.08))
                .bg(crate::theme::ink(0.045))
                .px(px(8.0))
                .text_size(px(12.0))
                .child(
                    div()
                        .flex_none()
                        .size(px(20.0))
                        .rounded(px(6.0))
                        .bg(crate::theme::ink(0.09))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            crate::icons::icon(crate::icons::CHAT_ROUND_LINE)
                                .size(px(12.0))
                                .text_color(theme.text_muted),
                        ),
                )
                .child(
                    div()
                        .flex_none()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text_muted)
                        .child(t!("conversation_transcript.question.label")),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .text_color(theme.text.opacity(0.9))
                        .child(value),
                ),
        )
        .into_any_element()
}

/// A collapsed skill invocation / skill-file read (ADR-metadata-only-skill-advertising): the skill's
/// name in the accent colour with a cube glyph — clicking opens the source
/// `SKILL.md` in the workspace file tab (right pane) so the user can
/// inspect exactly what the agent was told to follow. Right-aligned like
/// the user bubble it replaces. `on_open` carries the click (a listener
/// emitting [`TranscriptEvent::OpenSkillFile`], the shell's file-open
/// path); `None` leaves the chip inert.
fn skill_chip(
    name: SharedString,
    file: SharedString,
    pending: bool,
    on_open: Option<impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static>,
    theme: &Theme,
) -> AnyElement {
    let clickable_id = (!file.is_empty()).then(|| name.clone());
    let chip = div().py(px(4.0)).w_full().flex().justify_end().child(
        div()
            .min_h(px(34.0))
            .flex()
            .items_center()
            .gap(px(7.0))
            .overflow_hidden()
            .rounded(px(10.0))
            .bg(crate::theme::ink(0.06))
            .px(px(12.0))
            .text_size(px(13.0))
            .when(pending, |el| el.opacity(0.65))
            .child(
                crate::icons::icon(crate::icons::CUBE)
                    .size(px(15.0))
                    .text_color(theme.accent),
            )
            .child(
                div()
                    .flex_none()
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme.accent)
                    .child(name),
            ),
    );
    match (clickable_id, on_open) {
        (Some(id), Some(on_open)) => chip
            .id(id)
            .cursor_pointer()
            .hover(|el| el.opacity(0.8))
            .on_click(on_open)
            .into_any_element(),
        _ => chip.into_any_element(),
    }
}

/// A small glyph standing in for the tool's icon (holt uses an icon set; a
/// quiet monochrome character keeps the tile without shipping SVGs).
/// The glyph for a tool call (holt tool-chip.tsx `toolIcon`, Solar set).
fn tool_icon_path(call: &ToolCall) -> &'static str {
    match call {
        ToolCall::Exec { .. } => crate::icons::COMMAND,
        ToolCall::ReadFile { .. } | ToolCall::ApplyPatch { .. } => crate::icons::DOCUMENT,
        ToolCall::ReadChat { .. } => crate::icons::CHAT_ROUND_LINE,
        ToolCall::WriteFile { .. } => crate::icons::DOCUMENT_ADD,
        ToolCall::EditFile { .. } => crate::icons::PEN,
        ToolCall::Search { .. } => crate::icons::MAGNIFER,
        ToolCall::ListDir { .. } | ToolCall::Glob { .. } => crate::icons::FOLDER_WITH_FILES,
        ToolCall::WebFetch { .. } | ToolCall::WebSearch { .. } => crate::icons::GLOBAL,
        ToolCall::Todo { .. } => crate::icons::CHECKLIST,
        ToolCall::ScheduleRoutine { .. } => crate::icons::CLOCK_CIRCLE,
        call if is_agent_call(call) => crate::icons::BOT,
        ToolCall::Mcp { .. } | ToolCall::Unknown { .. } => crate::icons::WIDGET,
    }
}

/// The inline trailing affordance on a chip header, when it has one.
enum ChipTrail {
    /// Expand/collapse chevron — flipped while the detail body is open.
    Chevron { open: bool },
    /// Top-right "opens elsewhere" arrow — the spawn chip's link to its
    /// subagent tab.
    OpenArrow,
}

fn subagent_avatar_mood(tool: &ToolItem) -> AvatarMood {
    if tool.is_error
        || (tool.subagent_ref.is_some()
            && matches!(tool.subagent_status, Some(SubagentStatus::Failed)))
        // A withdrawn child (a stopped run) wears the static open face,
        // not the smile — cancelled is not done (issue #77).
        || matches!(tool.subagent_status, Some(SubagentStatus::Cancelled))
    {
        AvatarMood::Failed
    } else if matches!(tool.subagent_status, Some(SubagentStatus::Running)) || !tool.resolved {
        AvatarMood::Running
    } else {
        AvatarMood::Done
    }
}

/// The chip's content row: bare icon + label + detail line (+ inline trailing
/// affordance when the chip expands or links out). Shared between the plain
/// chip, the header of an expandable chip, and the spawn link chip. Flat by
/// design — no card chrome; the row is the chip.
///
/// Spawn chips carry their subagent's lifecycle VISUALLY, in the chip's own
/// language: while running the mini working spinner (the sidebar's) pulses
/// at the right of the ordinary static detail; done is the ordinary quiet
/// chip; failed takes the danger tint — no status words, no live text (a
/// header rewriting itself per stream delta read as noise — user report).
fn chip_header_row(
    tool: &ToolItem,
    identity: Option<AgentIdentity>,
    trail: Option<ChipTrail>,
    theme: &Theme,
    view: gpui::EntityId,
    cwd: Option<&str>,
    cx: &mut gpui::App,
) -> gpui::Div {
    let (chip_label, chip_detail) = tool_chip_content_in(&tool.call, cwd);
    let (label, detail) = if tool.is_thought {
        (
            t!("conversation_transcript.tool.thought_process"),
            String::new(),
        )
    } else {
        (Cow::Borrowed(chip_label), chip_detail)
    };
    // A bound spawn chip wears its assigned name, not the genus label.
    let label: SharedString = identity
        .as_ref()
        .map(|identity| identity.name.clone())
        .unwrap_or_else(|| SharedString::from(label));
    let running = tool.subagent_ref.is_some()
        && matches!(tool.subagent_status, Some(SubagentStatus::Running));
    // An ordinary tool mid-call (part not yet resolved): same trailing
    // spinner the subagent chip gets, so "what is it doing" is visible
    // without opening anything.
    let pending = !tool.is_thought && !tool.resolved && tool.subagent_ref.is_none();
    let failed = tool.is_error
        || (tool.subagent_ref.is_some()
            && matches!(tool.subagent_status, Some(SubagentStatus::Failed)));
    let tint = if failed {
        theme.danger
    } else {
        theme.text_muted
    };
    let avatar = identity
        .as_ref()
        .map(|identity| agent_avatar(identity, subagent_avatar_mood(tool), view, cx));
    div()
        .h(px(CHIP_HEIGHT))
        .w_full()
        .min_w_0()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .px(px(8.0))
        .text_size(px(12.0))
        .line_height(px(18.0))
        .child(match avatar {
            // The spawn chip leads with its 22px avatar face instead of the
            // glyph; the rail is a separate sibling, so widening the slot
            // doesn't move it.
            Some(avatar) => div()
                .size(px(22.0))
                .flex_none()
                .child(avatar)
                .into_any_element(),
            // Bare leading icon — the slot keeps the old tile's 18px
            // footprint so the guide rail hanging under it doesn't move.
            None => div()
                .size(px(18.0))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    crate::icons::icon(if tool.is_thought {
                        crate::icons::CHAT_ROUND_LINE
                    } else {
                        tool_icon_path(&tool.call)
                    })
                    .size(px(13.0))
                    .text_color(theme.text_muted.opacity(0.85)),
                )
                .into_any_element(),
        })
        .child(
            div()
                .flex_none()
                .h(px(18.0))
                .flex()
                .items_center()
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(tint)
                .child(label),
        )
        // The detail hugs its text (grow 0, shrink 1) so the trailing
        // affordance sits right after it; a long line still truncates.
        .when(!detail.is_empty(), |row| {
            row.child(
                div()
                    .min_w_0()
                    .flex_shrink(1.0)
                    .h(px(18.0))
                    .flex()
                    .items_center()
                    .truncate()
                    .text_color(if failed {
                        theme.danger
                    } else {
                        theme.text.opacity(0.85)
                    })
                    .child(SharedString::from(detail)),
            )
        })
        .when_some(tool.call.subagent_model(), |row, model| {
            // Which model the child runs on, when the spawn named one.
            //
            // In the trailing slot rather than suffixed onto the detail: the
            // detail is the truncating slot, and the model is exactly what a
            // reader scanning a fan-out of spawns wants left once the
            // descriptions are cut.
            //
            // Bare faint text, NOT a filled pill: the affordances either side
            // of it (spinner = running, arrow = opens the subagent) already
            // claim the trailing edge; giving a passive label the same chrome
            // made the row read as three buttons — the loudest thing in the
            // row was the one thing you cannot click.
            row.child(
                div()
                    .flex_none()
                    .h(px(18.0))
                    .flex()
                    .items_center()
                    .text_size(px(11.0))
                    .text_color(theme.text_faint)
                    .child(SharedString::from(model.to_owned())),
            )
        })
        .when(
            tool.subagent_usage.is_some()
                && matches!(
                    tool.subagent_status,
                    Some(SubagentStatus::Done)
                        | Some(SubagentStatus::Failed)
                        | Some(SubagentStatus::Cancelled)
                ),
            |row| {
                row.child(
                    div()
                        .flex_none()
                        .h(px(18.0))
                        .flex()
                        .items_center()
                        .text_size(px(11.0))
                        .text_color(theme.text_faint)
                        .child(SharedString::from(
                            t!(
                                "conversation_transcript.tool.tokens",
                                count = crate::token_display::compact_tokens(
                                    tool.subagent_usage.unwrap_or_default()
                                )
                            )
                            .into_owned(),
                        )),
                )
            },
        )
        .when_some(
            // The settled verdict (ADR-permission-modes-gate-mutations-no-os-sandbox): a small tinted marker after the
            // detail — "✓ Approved", "⊘ Denied · "note"", "⚡ Prefix exempt", …
            tool.gate.as_ref().and_then(|gate| match &gate.state {
                ToolGateState::Settled { verdict } => Some(super::verdict_chip(verdict)),
                ToolGateState::Pending { .. } => None,
            }),
            |row, (text, tint)| {
                row.child(
                    div()
                        .flex_none()
                        .h(px(18.0))
                        .flex()
                        .items_center()
                        .text_size(px(11.0))
                        .text_color(super::verdict_tint_color(tint, theme))
                        .child(SharedString::from(text)),
                )
            },
        )
        .when(running, |row| {
            // The sidebar working-row spinner, in the chip's trailing slot —
            // paint-local (fixed footprint), so it never moves the layout.
            row.child(div().flex_none().child(crate::loaders::mini_glyph_spinner(
                format!(
                    "subagent-chip-{}",
                    tool.subagent_ref.as_deref().unwrap_or_default()
                ),
                2.0,
                theme.glyph,
                view,
                cx,
            )))
        })
        .when(pending, |row| {
            row.child(div().flex_none().child(crate::loaders::mini_glyph_spinner(
                SharedString::from(format!(
                    "tool-chip-{}",
                    fnv1a(format!("{:?}", tool.call).as_bytes())
                )),
                2.0,
                theme.glyph,
                view,
                cx,
            )))
        })
        .when_some(trail, |row, trail| {
            // Inline trailing affordance (no tile): a chevron for the
            // output/diff accordion, or the open-arrow for spawn chips.
            row.child(match trail {
                ChipTrail::Chevron { open } => div()
                    .flex_none()
                    .text_size(px(10.0))
                    .text_color(theme.text_muted.opacity(0.8))
                    .child(SharedString::from(if open { "▾" } else { "▸" })),
                ChipTrail::OpenArrow => div().flex_none().child(
                    crate::icons::icon(crate::icons::ARROW_UP_RIGHT)
                        .size(px(11.0))
                        .text_color(theme.text_muted.opacity(0.8)),
                ),
            })
        })
}

/// The header row of an expandable chip card.
fn chip_header(
    tool: &ToolItem,
    identity: Option<AgentIdentity>,
    open: bool,
    theme: &Theme,
    view: gpui::EntityId,
    cwd: Option<&str>,
    cx: &mut gpui::App,
) -> gpui::Div {
    chip_header_row(
        tool,
        identity,
        Some(ChipTrail::Chevron { open }),
        theme,
        view,
        cwd,
        cx,
    )
}

impl Render for Transcript {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let typography_generation = crate::typography::generation(cx);
        if self.typography_generation != typography_generation {
            self.typography_generation = typography_generation;
            // `refresh_windows` re-lays out visible rows, but ListState keeps
            // measured heights for virtualized rows outside the viewport.
            // Mark every row unmeasured while retaining height hints and a
            // proportional scroll anchor; GPUI will refresh each measurement
            // as the row enters its layout range.
            self.list.remeasure();
        }
        // Release gpui-side decoded copies of any images the attachment LRU
        // evicted since the last frame (no-op when nothing was evicted).
        crate::images::flush_evicted(Some(window), cx);
        // Own-turn driver: measurements are only authoritative after layout,
        // so reservation sizing, the send glide, and the outgrown-handoff
        // each advance at most once per requested frame. Scheduled on every
        // frame while an anchor is live (not just on kicks) so viewport
        // resizes and streaming growth re-derive the reservation; the step
        // only notifies on change, so a settled hold schedules no next frame.
        if (self.own_turn.is_some() || self.own_turn_kick) && !self.own_turn_scheduled {
            self.own_turn_scheduled = true;
            let entity = cx.weak_entity();
            window.on_next_frame(move |_, cx| {
                entity
                    .update(cx, |this: &mut Transcript, cx| {
                        this.own_turn_scheduled = false;
                        this.step_own_turn(cx);
                    })
                    .ok();
            });
        }
        // Spring driver: one on_next_frame callback at a time; each tick
        // notifies, which re-enters render and schedules the next frame until
        // the spring parks. Reduced motion never schedules (sync snaps).
        if self.pinned
            && !motion::reduced_motion(cx)
            && !self.spring_scheduled
            && self.spring_should_run()
        {
            self.spring_scheduled = true;
            let entity = cx.weak_entity();
            window.on_next_frame(move |_, cx| {
                entity
                    .update(cx, |this: &mut Transcript, cx| {
                        this.spring_scheduled = false;
                        this.step_spring(cx);
                    })
                    .ok();
            });
        }
        // Programmatic `scroll_to` does not invoke the list's user-scroll
        // handler. Refresh distance-derived state once layout has measured the
        // replay, guarded so a stale A callback cannot mutate B (or a newer A).
        if self.viewport_finalize_pending && !self.viewport_finalize_scheduled {
            self.viewport_finalize_scheduled = true;
            let token = ViewportFinalizeToken {
                generation: self.viewport_generation,
                layout_revision: self.viewport_layout_revision,
            };
            let entity = cx.weak_entity();
            window.on_next_frame(move |_, cx| {
                entity
                    .update(cx, |this: &mut Transcript, cx| {
                        this.viewport_finalize_scheduled = false;
                        if !token.still_current(this.viewport_generation) {
                            if this.viewport_finalize_pending {
                                cx.notify();
                            }
                            return;
                        }
                        let distance = this.distance_from_bottom();
                        this.last_scroll_distance = distance;
                        this.show_jump_button = distance > SCROLL_BUTTON_THRESHOLD_PX
                            && !this.pinned
                            && !this.own_turn.as_ref().is_some_and(|turn| turn.held);
                        if token.layout_settled(this.viewport_layout_revision) {
                            this.viewport_finalize_pending = false;
                        }
                        cx.notify();
                    })
                    .ok();
            });
        }
        let rail = self.render_rail(cx);
        // The scroll-to-bottom pill is rendered by the SHELL (conversation
        // region overlay) so it floats just above the composer, independently
        // of the transcript list.
        let list_el = list(self.list.clone(), cx.processor(Self::render_row))
            .size_full()
            .with_sizing_behavior(gpui::ListSizingBehavior::Auto);
        let content = list_el.into_any_element();
        // The list's whole content, for the selection surface's bounds: what
        // it shows, how far down it is scrolled, and how far it can still go.
        let viewport = self.list.viewport_bounds();
        let content_bounds = content_bounds(
            viewport,
            -self.list.scroll_px_offset_for_scrollbar().y,
            self.list.max_offset_for_scrollbar().y,
        );
        let root = div()
            .relative()
            .size_full()
            .min_h_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(Self::on_selection_mouse_down),
            )
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_selection_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_selection_mouse_up))
            // FIRST child ⇒ paints first: starts the selection surface's
            // record of the frame before any row's text reports to it.
            .child(self.selection.frame_start())
            .child(content)
            // After every row and before what overlays them: publishes the
            // frame's text and registers the transcript
            // (markdown/selection.rs).
            .child(self.selection.frame_end(viewport, content_bounds))
            .child(rail)
            .children(self.render_expanded_workflow(cx));
        if let Some(preview) = self.attachment_preview.clone() {
            return root.child(preview);
        }
        root
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript::tool::THOUGHT_VIEWPORT_HEIGHT;
    use holt_proto::view::tool_chip_content;

    #[gpui::test]
    fn nested_compaction_scroll_does_not_move_transcript_list(cx: &mut gpui::TestAppContext) {
        let cx = cx.add_empty_window();
        let outer = gpui::ListState::new(4, gpui::ListAlignment::Top, gpui::px(200.0));
        let inner = gpui::ScrollHandle::new();

        struct TestView {
            outer: gpui::ListState,
            inner: gpui::ScrollHandle,
        }

        impl gpui::Render for TestView {
            fn render(
                &mut self,
                _: &mut gpui::Window,
                _: &mut gpui::Context<Self>,
            ) -> impl gpui::IntoElement {
                let inner = self.inner.clone();
                gpui::list(self.outer.clone(), move |ix, _, _| {
                    if ix == 0 {
                        gpui::div()
                            .h(gpui::px(100.0))
                            .child(
                                gpui::div()
                                    .id("compaction-body")
                                    .h(gpui::px(50.0))
                                    .flex()
                                    .flex_col()
                                    .overflow_y_scroll()
                                    .track_scroll(&inner)
                                    .occlude()
                                    .children((0..10).map(|_| gpui::div().h(gpui::px(20.0)))),
                            )
                            .into_any()
                    } else {
                        gpui::div().h(gpui::px(100.0)).into_any()
                    }
                })
                .w_full()
                .h_full()
            }
        }

        let view = cx.update(|_, cx| {
            cx.new(|_| TestView {
                outer: outer.clone(),
                inner: inner.clone(),
            })
        });
        cx.draw(
            gpui::point(gpui::px(0.0), gpui::px(0.0)),
            gpui::size(gpui::px(100.0), gpui::px(100.0)),
            |_, _| view.clone().into_any_element(),
        );

        cx.simulate_event(gpui::ScrollEvent {
            position: gpui::point(gpui::px(50.0), gpui::px(25.0)),
            delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.0), gpui::px(-40.0))),
            ..Default::default()
        });

        assert_eq!(outer.logical_scroll_top().item_ix, 0);
        assert_eq!(outer.logical_scroll_top().offset_in_item, gpui::px(0.0));
        assert_eq!(inner.offset().y, gpui::px(-40.0));
    }

    /// ADR-nested-scroll-containers-isolate-wheel-events chaining: at the nested viewport's scroll boundary the
    /// wheel's unabsorbed remainder moves the OUTER list, instead of
    /// dead-ending. The inner body is 50px tall with 200px of content (max
    /// offset 150); the outer list has four 100px items in a 100px window.
    /// The body must be a BLOCK div capped by max_h (the skill/compaction
    /// shape): a fixed-height flex column lets taffy shrink the children
    /// into the container and the scroll extent degenerates to zero.
    #[gpui::test]
    fn nested_scroll_chains_to_transcript_list_at_bounds(cx: &mut gpui::TestAppContext) {
        let cx = cx.add_empty_window();
        let outer = gpui::ListState::new(4, gpui::ListAlignment::Top, gpui::px(200.0));
        let inner = gpui::ScrollHandle::new();

        struct TestView {
            outer: gpui::ListState,
            inner: gpui::ScrollHandle,
        }

        impl gpui::Render for TestView {
            fn render(
                &mut self,
                _: &mut gpui::Window,
                _: &mut gpui::Context<Self>,
            ) -> impl gpui::IntoElement {
                let inner = self.inner.clone();
                let outer = self.outer.clone();
                gpui::list(self.outer.clone(), move |ix, _, _| {
                    if ix == 0 {
                        let wheel_inner = inner.clone();
                        let wheel_outer = outer.clone();
                        gpui::div()
                            .h(gpui::px(100.0))
                            .child(
                                gpui::div()
                                    .id("chaining-body")
                                    .max_h(gpui::px(50.0))
                                    .overflow_y_scroll()
                                    .track_scroll(&inner)
                                    .occlude()
                                    .on_scroll(move |_, _, _| {
                                        forward_scroll_remainder(&wheel_outer, &wheel_inner);
                                    })
                                    .children((0..10).map(|_| gpui::div().h(gpui::px(20.0)))),
                            )
                            .into_any()
                    } else {
                        gpui::div().h(gpui::px(100.0)).into_any()
                    }
                })
                .w_full()
                .h_full()
            }
        }

        let view = cx.update(|_, cx| {
            cx.new(|_| TestView {
                outer: outer.clone(),
                inner: inner.clone(),
            })
        });
        cx.draw(
            gpui::point(gpui::px(0.0), gpui::px(0.0)),
            gpui::size(gpui::px(100.0), gpui::px(100.0)),
            |_, _| view.clone().into_any_element(),
        );

        let wheel = |delta_y: f32| gpui::ScrollEvent {
            position: gpui::point(gpui::px(50.0), gpui::px(25.0)),
            delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.0), gpui::px(delta_y))),
            ..Default::default()
        };

        // Mid-body: the inner absorbs the whole delta, the outer stays put.
        cx.simulate_event(wheel(-40.0));
        assert_eq!(inner.offset().y, gpui::px(-40.0));
        assert_eq!(outer.logical_scroll_top().item_ix, 0);
        assert_eq!(outer.logical_scroll_top().offset_in_item, gpui::px(0.0));

        // Past the bottom: the inner keeps 110 of the 200 (clamped at -150),
        // the remaining 90 move the outer list.
        cx.simulate_event(wheel(-200.0));
        assert_eq!(inner.offset().y, gpui::px(-150.0));
        assert_eq!(outer.logical_scroll_top().item_ix, 0);
        assert_eq!(outer.logical_scroll_top().offset_in_item, gpui::px(90.0));

        // A second wheel event in the SAME frame: the clamped write-back
        // keeps the first overshoot from being forwarded twice — exactly
        // 200 more reach the outer list, no more.
        cx.simulate_event(wheel(-200.0));
        assert_eq!(inner.offset().y, gpui::px(-150.0));
        assert_eq!(outer.logical_scroll_top().item_ix, 2);
        assert_eq!(outer.logical_scroll_top().offset_in_item, gpui::px(90.0));

        // Back up past the top: the inner absorbs 150, 250 chain upward.
        cx.simulate_event(wheel(400.0));
        assert_eq!(inner.offset().y, gpui::px(0.0));
        assert_eq!(outer.logical_scroll_top().item_ix, 0);
        assert_eq!(outer.logical_scroll_top().offset_in_item, gpui::px(40.0));

        // Inner already at the top: the whole delta chains; the outer
        // clamps at its own top.
        cx.simulate_event(wheel(100.0));
        assert_eq!(inner.offset().y, gpui::px(0.0));
        assert_eq!(outer.logical_scroll_top().item_ix, 0);
        assert_eq!(outer.logical_scroll_top().offset_in_item, gpui::px(0.0));
    }

    #[test]
    fn auto_flip_arms_only_on_an_unpinned_edge() {
        // First sight seeds silently — a new row appears at its height.
        assert!(!auto_flip_armed(None, None, true));
        assert!(!auto_flip_armed(None, None, false));
        // Steady state (streaming growth included) never re-arms.
        assert!(!auto_flip_armed(None, Some(true), true));
        assert!(!auto_flip_armed(None, Some(false), false));
        // The flip on an existing, unpinned row arms: the tail moving off
        // the group, a thought losing the tail, the settle…
        assert!(auto_flip_armed(None, Some(true), false));
        // …and, symmetrically, a re-open.
        assert!(auto_flip_armed(None, Some(false), true));
        // A user pin masks the auto rule entirely, either way.
        assert!(!auto_flip_armed(Some(true), Some(true), false));
        assert!(!auto_flip_armed(Some(false), Some(false), true));
    }

    /// The retry chip counts down off the notice's deadline: the same notice
    /// read a second later must read one second less, instead of repeating
    /// the attempt's total backoff until the next attempt splices a new chip.
    #[test]
    fn retry_chip_counts_down_from_the_notice_deadline() {
        let retry_at_ms = 10_000;
        assert_eq!(remaining_retry_secs(retry_at_ms, 1_000), 9);
        assert_eq!(remaining_retry_secs(retry_at_ms, 8_200), 2);
        // Sub-second remainders round up, and a fired deadline floors at 1 s
        // until the next notice (or the first resumed frame) drops the chip.
        assert_eq!(remaining_retry_secs(1_500, 0), 2);
        assert_eq!(remaining_retry_secs(0, 0), 1);
        assert_eq!(remaining_retry_secs(0, 5_000), 1);
    }

    #[test]
    fn retry_ring_tracks_the_remaining_backoff_fraction() {
        assert_eq!(remaining_retry_fraction(30_000, 30_000, 0), 1.0);
        assert_eq!(remaining_retry_fraction(30_000, 30_000, 15_000), 0.5);
        assert_eq!(remaining_retry_fraction(30_000, 30_000, 31_000), 0.0);
        assert_eq!(remaining_retry_fraction(0, 0, 0), 0.0);
    }

    #[test]
    fn provider_errors_compact_summaries_and_format_payloads() {
        let raw = r#"429 {"error":{"type":"exceeded_current_quota_error","message":"You've reached your 5-hour usage limit."},"type":"error"}"#;
        assert_eq!(
            provider_error_summary(raw),
            "429 · You've reached your 5-hour usage limit."
        );
        let payload = provider_error_payload(raw);
        assert!(payload.starts_with("{\n  \"error\": {"));
        assert!(payload.contains("\n    \"message\": \"You've reached your 5-hour usage limit.\""));
        assert_eq!(
            provider_error_payload("connection reset by peer"),
            "connection reset by peer"
        );
        assert_eq!(provider_error_payload("429 {not-json}"), "429 {not-json}");
        assert_eq!(
            provider_error_summary("connection reset by peer"),
            "connection reset by peer"
        );
        assert_eq!(provider_error_summary("429 {not-json}"), "429 {not-json}");
    }

    #[test]
    fn provider_timeout_compacts_to_friendly_toast_copy() {
        let _locale = crate::i18n::tests::locale_lock();
        let message = "The provider stopped responding: no event arrived for 300000 ms, so the request was closed";
        assert_eq!(provider_idle_timeout_ms(message), Some(300_000));
        assert_eq!(
            error_copy(message, None),
            (
                "Provider timed out".into(),
                "No response for 5 minutes. The request was closed.".into()
            )
        );
        assert_eq!(provider_idle_timeout_ms("connection reset by peer"), None);
        let details = serde_json::json!({
            "diagnostics": [{
                "type": "http_transport_error",
                "details": { "causeChain": ["unexpected EOF"] }
            }]
        });
        assert_eq!(
            error_copy("error decoding response body", Some(&details)),
            (
                "Error".into(),
                "error decoding response body · unexpected EOF".into()
            )
        );
    }

    #[test]
    fn multiline_command_flattens_to_one_chip_line() {
        // The user's breaker: a multi-line script in a Run chip. The detail
        // must come out as ONE sanitized line — the chip's fixed-height row
        // then truncates it with an ellipsis like the original's CSS.
        let (label, detail) = tool_chip_content(&ToolCall::Exec {
            command: "set -e\nfixture_in_original=0\n\tgrep -c  \"x\"".into(),
        });
        assert_eq!(label, "Run");
        assert_eq!(detail, "set -e fixture_in_original=0 grep -c \"x\"");
        assert!(!detail.contains('\n'));
        // The chip row height is a constant, independent of content shape.
        assert_eq!(chips_height(1), CHIPS_TOP_PAD + CHIP_HEIGHT);
        // Every detail kind is sanitized (MCP inputs / queries are model text).
        let (_, q) = tool_chip_content(&ToolCall::WebSearch {
            query: "line one\nline two".into(),
        });
        assert_eq!(q, "line one line two");
    }

    /// A mounted transcript whose first entry is a thought of `paragraphs`
    /// paragraphs (999-style flattened rows), followed by filler entries so
    /// the list itself can scroll; the thought's group and chip are open.
    fn mounted_thought(
        cx: &mut gpui::TestAppContext,
        streaming: bool,
        paragraphs: usize,
    ) -> (
        gpui::Entity<Transcript>,
        &mut gpui::VisualTestContext,
        usize,
    ) {
        use gpui::AppContext as _;
        cx.update(|cx| cx.set_global(crate::theme::Theme::default()));
        let state = cx.new(|_| crate::state::AppState::new());
        let (transcript, cx) = cx.add_window_view(|_, cx| Transcript::new(state.clone(), cx));
        let text = (0..paragraphs)
            .map(|i| format!("para {i}"))
            .collect::<Vec<_>>()
            .join("\n\n");
        let status = if streaming {
            holt_doc::MessageStatus::Streaming
        } else {
            holt_doc::MessageStatus::Complete
        };
        state.update(cx, |s, cx| {
            s.selected_chat = Some("chat-1".into());
            let mut entries = vec![holt_doc::SessionMessageEntry {
                id: "m-1".into(),
                role: holt_doc::MessageRole::Assistant,
                parts: vec![holt_doc::MessagePart::Reasoning {
                    id: "r0".into(),
                    text,
                }],
                created_at: 0,
                device_id: "dev".into(),
                status: Some(status),
                continuation_of: None,
            }];
            for i in 0..40 {
                entries.push(holt_doc::SessionMessageEntry {
                    id: format!("filler-{i}"),
                    role: holt_doc::MessageRole::User,
                    parts: vec![holt_doc::MessagePart::Text {
                        id: format!("t{i}"),
                        text: "filler".into(),
                    }],
                    created_at: 0,
                    device_id: "dev".into(),
                    status: Some(holt_doc::MessageStatus::Complete),
                    continuation_of: None,
                });
            }
            s.transcript = entries;
            s.transcript_replayed = true;
            cx.notify();
        });
        cx.run_until_parked();
        // 80 paragraphs flatten to 2n−1 rows (a blank separator between
        // each pair).
        let rows = 2 * paragraphs - 1;
        transcript.update(cx, |t, cx| {
            t.folds.insert(
                "m-1#g0".into(),
                FoldState {
                    open: Some(true),
                    ..Default::default()
                },
            );
            t.tool_details.insert(
                "m-1#g0#d0".into(),
                FoldState {
                    open: Some(true),
                    ..Default::default()
                },
            );
            // The transcript pins to its bottom, where the fillers are; the
            // thought is the first row.
            t.pinned = false;
            t.list.scroll_to(gpui::ListOffset {
                item_ix: 0,
                offset_in_item: gpui::px(0.0),
            });
            cx.notify();
        });
        cx.run_until_parked();
        (transcript, cx, rows)
    }

    /// The expanded Thought detail is a nested reading viewport
    /// (ADR-nested-scroll-containers-isolate-wheel-events): 320px tall
    /// however long the thought, the wheel over it scrolls the thought and
    /// not the transcript, and the remainder chains to the list at its edge.
    #[gpui::test]
    fn thought_detail_scrolls_in_its_viewport_and_chains_at_its_edge(
        cx: &mut gpui::TestAppContext,
    ) {
        let (transcript, cx, rows) = mounted_thought(cx, false, 80);
        let viewport = cx
            .debug_bounds("m-1#g0#d0-thought-viewport")
            .expect("the thought viewport drawn");
        assert_eq!(viewport.size.height, gpui::px(THOUGHT_VIEWPORT_HEIGHT));
        let content_h = rows as f32 * OUTPUT_LINE_HEIGHT + 12.0;
        let max_offset = gpui::px(content_h - THOUGHT_VIEWPORT_HEIGHT);
        let wheel = |delta_y: f32| gpui::ScrollEvent {
            position: viewport.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.0), gpui::px(delta_y))),
            ..Default::default()
        };
        let inner_offset = |transcript: &gpui::Entity<Transcript>,
                            cx: &mut gpui::VisualTestContext| {
            transcript.read_with(cx, |t, _| {
                t.nested_scrolls
                    .get(&SharedString::from("m-1#g0#d0"))
                    .expect("the viewport's scroll handle")
                    .offset()
                    .y
            })
        };
        // A settled thought opens at its top; mid-viewport the wheel is the
        // thought's alone.
        assert_eq!(inner_offset(&transcript, cx), gpui::px(0.0));
        cx.simulate_event(wheel(-40.0));
        cx.run_until_parked();
        assert_eq!(inner_offset(&transcript, cx), gpui::px(-40.0));
        transcript.read_with(cx, |t, _| {
            let top = t.list.logical_scroll_top();
            assert_eq!(top.item_ix, 0);
            assert_eq!(top.offset_in_item, gpui::px(0.0));
        });
        // Past the bottom edge the thought clamps and the remainder moves
        // the transcript.
        cx.simulate_event(wheel(-5000.0));
        cx.run_until_parked();
        assert_eq!(inner_offset(&transcript, cx), -max_offset);
        transcript.read_with(cx, |t, _| {
            let top = t.list.logical_scroll_top();
            assert!(
                top.item_ix > 0 || top.offset_in_item > gpui::px(0.0),
                "the remainder chained to the list"
            );
        });
    }

    /// A streaming thought's viewport follows its tail — until the user
    /// scrolls it, which hands the viewport over for good.
    #[gpui::test]
    fn a_live_thought_viewport_follows_its_tail_until_scrolled(cx: &mut gpui::TestAppContext) {
        let (transcript, cx, rows) = mounted_thought(cx, true, 80);
        let viewport = cx
            .debug_bounds("m-1#g0#d0-thought-viewport")
            .expect("the thought viewport drawn");
        let content_h = rows as f32 * OUTPUT_LINE_HEIGHT + 12.0;
        let max_offset = gpui::px(content_h - THOUGHT_VIEWPORT_HEIGHT);
        let offset = |transcript: &gpui::Entity<Transcript>, cx: &mut gpui::VisualTestContext| {
            transcript.read_with(cx, |t, _| {
                t.nested_scrolls
                    .get(&SharedString::from("m-1#g0#d0"))
                    .expect("the viewport's scroll handle")
                    .offset()
                    .y
            })
        };
        assert_eq!(offset(&transcript, cx), -max_offset, "opened at the tail");
        // The user scrolls up inside: the viewport is theirs now, and a
        // later frame does not snap it back.
        cx.simulate_event(gpui::ScrollEvent {
            position: viewport.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.0), gpui::px(40.0))),
            ..Default::default()
        });
        cx.run_until_parked();
        assert_eq!(offset(&transcript, cx), -max_offset + gpui::px(40.0));
        transcript.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        assert_eq!(
            offset(&transcript, cx),
            -max_offset + gpui::px(40.0),
            "a re-render keeps the user's position"
        );
    }
}
