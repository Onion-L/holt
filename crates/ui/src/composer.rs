//! The composer: a hand-rolled multiline text input ([`input`]), the
//! compact↔expanded flip ([`layout`], [`morph`]), the Send/Queue/Stop morph
//! ([`send_mode`]), optimistic send with failure recovery ([`send`]), per-chat
//! drafts and staged attachments ([`staging`]), the completion popups
//! ([`popups`]), file-mention chips ([`mentions`]), and the question wizard
//! ([`wizard`]) that replaces the composer while a run awaits input.
//!
//! Pure decision logic (flip, auto-grow math, button morph, wizard reducer,
//! pending-input detection) lives in free functions/structs with unit tests;
//! the gpui element only feeds them measurements.

pub(crate) mod approval_bar;
mod input;
mod input_element;
mod layout;
mod mentions;
mod morph;
mod popups;
mod queue;
mod send;
mod send_mode;
mod slash;
mod staging;
mod wizard;

pub use input::*;
pub use layout::*;
pub use mentions::{SentMentionSpan, sent_mention_display};
pub use morph::*;
pub use send_mode::*;
pub use wizard::{Wizard, WizardStep};

use approval_bar::{ApprovalBar, PendingApproval};
use layout::composer_width_changed;
use popups::{FileMentionState, SlashState};

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use gpui::{
    App, Context, Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent, SharedString,
    Subscription, Task, Window, div, prelude::*, px,
};

use holt_proto::{ProviderId, SlashCommand};

use crate::i18n::t;
use crate::image_viewer::{ImageViewer, ImageViewerEvent, ViewerTarget};
use crate::motion;
use crate::path_refs::PathRef;
use crate::pickers::Pickers;
use crate::state::AppState;
use crate::theme::Theme;

// ---------------------------------------------------------------------------
// Composer wrapper
// ---------------------------------------------------------------------------

/// Events the shell listens for.
#[derive(Debug, Clone)]
pub enum ComposerEvent {
    /// A prompt was sent optimistically — give the transcript its exact row
    /// identity so it can anchor the prompt at the top with the reply's
    /// reserved space below it.
    Sent { chat_id: String, message_id: String },
    /// The blocked-send explanation's action (issue #71): deep-link to
    /// Settings → Providers, not the default section.
    OpenProviderSetup,
    /// `/side [content]` (dynamic-orchestration task 14): open a side-chat
    /// draft under `chat_id` — seeded and submitted once with `content`,
    /// empty and unsent without it. The shell owns the tab; the directive
    /// itself never reaches a queue.
    OpenSideChat {
        chat_id: String,
        content: Option<String>,
    },
}
pub struct Composer {
    state: Entity<AppState>,
    input: Entity<ComposerInput>,
    /// Composer actions row: repo/branch/provider-model/traits.
    /// Shared with the shell's new-session canvas, which renders the
    /// project target selector ([`Pickers::render_target_selectors`]).
    pickers: Entity<Pickers>,
    /// Draft text per chat key ("" = new-chat canvas), surviving navigation.
    drafts: HashMap<String, String>,
    /// Staged-but-unsent path references per chat key (picker/drag/paste/
    /// managed chips; path_refs.rs) — memory-only, key-swapped lifecycle,
    /// like `drafts`: navigating away and back restores them.
    path_refs: HashMap<String, Vec<PathRef>>,
    pasting: HashMap<String, usize>,
    preview_path_pending: Option<SharedString>,
    /// In-flight thumbnail loads (images.rs shared cache); keyed by path so
    /// concurrent renders never double-fetch.
    /// The image being viewed in the zoomable viewer (click a thumbnail).
    preview: Option<Entity<ImageViewer>>,
    /// The viewer's Closed subscription (owner clears the field + refocuses).
    viewer_close_sub: Option<gpui::Subscription>,
    /// Focus grab deferred to the next render (the `HOLT_ATTACH_PREVIEW`
    /// boot knob opens the viewer without a `Window`).
    preview_focus_pending: bool,
    /// In-flight file-picker prompt (paperclip).
    picker_task: Option<Task<()>>,
    mention_task: Option<Task<()>>,
    mention: FileMentionState,
    slash_task: Option<Task<()>>,
    /// In-flight `ListSkills` fetch for the slash popup (cwd-scoped —
    /// skills are provider-agnostic and never refetch per provider).
    slash_skills_task: Option<Task<()>>,
    slash: SlashState,
    /// Advertised commands per provider (one `ListCommands` per provider per
    /// composer lifetime; the engine caches discovery on its side too).
    slash_cache: HashMap<ProviderId, Vec<SlashCommand>>,
    /// Slash-popup row scroll — the stack overflows into a wheel/keyboard-
    /// scrollable list once it outgrows the card.
    slash_scroll: gpui::ScrollHandle,
    /// File-mention popup row scroll (same treatment).
    mention_scroll: gpui::ScrollHandle,
    /// Shared scrollbar hover/drag state for both popups' floating rails —
    /// they never show at once (mutually exclusive by token shape).
    popup_bar: crate::popover::MenuScrollbarState,
    current_key: String,
    /// Plan Mode selected on the new-chat canvas before a chat exists.
    plan_mode_draft: bool,
    sending: bool,
    failed_submissions: std::collections::HashMap<String, FailedSubmission>,
    /// The composer's failure notice: the text snapshot rendered as-is,
    /// and whether it is the engine-not-connected class — the one styled
    /// amber. The class is a TYPED flag, never derived from comparing the
    /// text: the snapshot freezes the locale it was written in, while the
    /// styling decision renders in the current one, so a language switch
    /// between the failure and this frame would re-file the notice from
    /// amber to red if the text were the key.
    failure: Option<FailureNotice>,
    /// The last landed send's target/status for this chat (task 33):
    /// busy-time reply or queued. Shown as a quiet caption; chat-scoped.
    send_target: Option<(String, SharedString)>,
    /// The chat key `failure` belongs to (`None` = global, e.g. "Engine not
    /// connected"). Chat-scoped failures survive navigation and render only
    /// under their own chat — a blanket clear-on-switch erased the one
    /// visible trace of a failed send (2026-08-19).
    failure_key: Option<String>,
    /// Armed Interrupt confirmation (CONTEXT.md): `Some(deadline)` between
    /// the first Esc press and its lapse. Enter never arms. View-layer
    /// transient — cleared by the confirming press, the reset timer, the
    /// Turn's end (a state frame reading not-live), or a chat switch.
    interrupt_arm: Option<Instant>,
    wizard: Option<Wizard>,
    wizard_focus: FocusHandle,
    /// The confirm-changes approval bar that takes over the composer
    /// while a gate pends (ADR-permission-modes-gate-mutations-no-os-sandbox) — the wizard's takeover pattern over
    /// the same shared input.
    approval_bar: Option<ApprovalBar>,
    approval_bar_focus: FocusHandle,
    /// Gates answered locally: suppresses the bar until the doc frame
    /// marks them settled (the wizard's `answered_requests` mirror).
    answered_approvals: HashSet<String>,
    /// Focus grab deferred to the bar's first frame: the bar's own focus
    /// handle owns the keyboard by default, so arrows/Enter/digits never
    /// reach the shared input's caret bindings.
    approval_bar_focus_pending: bool,
    /// Inline editor for one pending queue message (queue.rs). Never touches
    /// `drafts` — the composer's own text is unrelated text being composed.
    queue_edit: Option<queue::QueueEdit>,
    /// Queue edit/delete RPC slot — a dropped in-flight save would strand
    /// `queue_busy` and freeze the row actions.
    queue_task: Option<Task<()>>,
    queue_busy: bool,
    /// Transient-pending grace (see `composer/queue.rs`): when the queue's
    /// only content is a just-sent item the driver is about to admit, the
    /// panel waits out `QUEUE_PENDING_GRACE` instead of flashing "Queued
    /// (1)" for the milliseconds admission takes.
    queue_pending_since: Option<Instant>,
    queue_pending_grace_task: Option<Task<()>>,
    /// The pending-row drag (queue.rs): which row is being dragged and the
    /// insertion slot under the pointer. Cleared when the drop lands or the
    /// drag leaves the window.
    queue_drag: Option<queue::QueueDragState>,
    /// `uniform_list` scroll position for the pending rows; the drag's
    /// pointer-to-slot math subtracts its offset.
    queue_scroll: gpui::UniformListScrollHandle,
    /// Requests already answered locally (suppresses the panel until the doc
    /// frame marks them resolved).
    answered_requests: HashSet<String>,
    advance_task: Option<Task<()>>,
    send_task: Option<Task<()>>,
    /// Interrupt/answer commands get their own slot: assigning `send_task`
    /// DROPPED an in-flight send future mid-upload — no banner, no cleanup,
    /// `sending` stuck true forever (2026-08-19 incident, "press Stop while
    /// a send grinds" shape).
    action_task: Option<Task<()>>,
    // -- compact/expanded flip state (hysteresis; see `composer_flip`) --
    /// Current layout mode (persisted across frames — never derived fresh).
    expanded_mode: bool,
    /// `layout_epoch` of the measurement that caused the last flip: the flip is
    /// re-evaluated only after the input has been laid out in the new mode, so
    /// at most one flip can happen per layout pass.
    flip_epoch: u64,
    /// Compact-mode input capacity, learned while compact (layout-stable).
    compact_capacity: f32,
    /// Input width first measured after expanding — container-width deltas
    /// while expanded shift `compact_capacity` by the same amount.
    expanded_anchor: f32,
    /// Last input width seen in the current mode (resize detection).
    last_seen_width: f32,
    /// Stable outer composer width supplied by the shell. Unlike Taffy's
    /// provisional input measurements, this changes only when the actual
    /// conversation column changes and can safely drive a follow-up render.
    last_available_width: Option<f32>,
    /// Set while an interactive resize is in flight; collapse is deferred
    /// until widths have settled for [`RESIZE_SETTLE_MS`].
    width_changed_at: Option<Instant>,
    settle_task: Option<Task<()>>,
    /// In-flight compact↔expanded morph (one per committed flip; manual
    /// drive — see [`FlipMorph`]).
    flip_morph: Option<FlipMorph>,
    /// Pill height actually rendered last frame — a committed flip morphs
    /// from here, so mid-flight reversals hand off without a jump.
    last_rendered_height: f32,
    /// Monotonic clock anchor for the morph timeline.
    morph_clock: Instant,
    /// Set on every session/route change: flips committed before this instant
    /// SNAP instead of morphing (see [`ROUTE_SNAP_MS`]).
    route_snap_until: Option<Instant>,
    _observe: Subscription,
    _pickers_observe: Subscription,
    _input_events: Subscription,
}

/// A send whose reply never arrived or failed: the frozen
/// payload for the retry, with the managed image references it carries —
/// tracked structurally (never by scanning draft or payload text) so a
/// staged image outlives its chip until the retry resolves.
#[derive(Clone)]
pub(crate) struct FailedSubmission {
    /// The composer text at send time — the retry fires when the draft
    /// still matches it verbatim.
    pub(crate) text: String,
    /// The original send method and parameters, retried verbatim.
    pub(crate) method: &'static str,
    pub(crate) params: serde_json::Value,
    /// The managed image references riding the payload; the release gate
    /// in `staging` holds their files until the retry resolves.
    pub(crate) managed_refs: Vec<PathRef>,
}

/// One composer failure: catalog text plus its class. Built from any
/// string at the call sites (`.into()`), with [`FailureNotice::offline`]
/// marking the engine-not-connected class.
#[derive(Clone)]
pub(crate) struct FailureNotice {
    pub(crate) text: SharedString,
    engine_not_connected: bool,
    /// The engine's storage failure for this chat, read from the live queue
    /// snapshot: not dismissable (the engine owns it), and its button is
    /// Continue rather than a resend (ADR-storage-errors-surface-outside-the-queue).
    storage: bool,
}

impl FailureNotice {
    /// The engine-not-connected notice — the amber class. Routed through
    /// [`Composer::fail_offline`] so the flag and the text never drift.
    fn offline() -> Self {
        Self {
            text: crate::state::engine_not_connected().into(),
            engine_not_connected: true,
            storage: false,
        }
    }

    /// The storage-failure notice — red, with Continue as its action.
    fn storage(text: Cow<'static, str>) -> Self {
        Self {
            text: text.into_owned().into(),
            engine_not_connected: false,
            storage: true,
        }
    }
}

impl From<SharedString> for FailureNotice {
    fn from(text: SharedString) -> Self {
        Self {
            text,
            engine_not_connected: false,
            storage: false,
        }
    }
}

impl From<Cow<'static, str>> for FailureNotice {
    fn from(text: Cow<'static, str>) -> Self {
        Self {
            text: text.into_owned().into(),
            engine_not_connected: false,
            storage: false,
        }
    }
}

impl From<String> for FailureNotice {
    fn from(text: String) -> Self {
        Self {
            text: text.into(),
            engine_not_connected: false,
            storage: false,
        }
    }
}

impl EventEmitter<ComposerEvent> for Composer {}

impl Composer {
    /// Record the engine-not-connected failure — the one class styled
    /// amber. Routed through here so the typed class flag and the text
    /// never drift apart; every other failure writes its text with
    /// `.into()` and defaults to the red class.
    pub(crate) fn fail_offline(&mut self) {
        self.failure = Some(FailureNotice::offline());
    }

    /// The picker entity, for the shell's canvas target selectors.
    pub fn pickers(&self) -> &Entity<Pickers> {
        &self.pickers
    }

    /// Feed the stable conversation-column width into responsive composer
    /// controls.
    pub fn set_available_width(&mut self, width: f32, cx: &mut Context<Self>) {
        let composer_width = width.clamp(0.0, COMPOSER_MAX_WIDTH);
        if composer_width_changed(self.last_available_width, composer_width) {
            self.last_available_width = Some(composer_width);
            // The usage popover spans the pill (column minus its horizontal
            // padding) so it reads as wide as the command menu.
            self.pickers.update(cx, |pickers, _| {
                pickers.set_composer_width(composer_width - 32.0)
            });
            // The shell renders before this child, so this queues one more
            // pass after the input has been laid out at its final width. That
            // pass can consume the completed measurement without emitting an
            // event from inside Taffy's multi-pass measurement callback.
            cx.notify();
        }
    }

    pub fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        crate::images::observe(cx);
        let input = cx.new(|cx| {
            // `ChatComposer` overrides Cmd-Enter (steer) on top of the shared
            // Composer map. Queue editors and other fields stay on `Composer`.
            let mut input = ComposerInput::with_context(
                t!("composer_input.placeholder.idle"),
                "Composer ChatComposer",
                cx,
            );
            input.enable_mentions();
            input
        });
        let pickers = cx.new(|cx| Pickers::new(state.clone(), cx));
        // The footer toolbar (checkout kind + ref picker) is rendered INLINE
        // by the composer from picker state — a pickers-side notify (refs
        // loaded, popover toggled, pick made) must repaint the composer too.
        let pickers_observe = cx.observe(&pickers, |_, _, cx| cx.notify());
        let observe = cx.observe(&state, |this: &mut Self, _, cx| this.on_state_changed(cx));
        let input_events = cx.subscribe(&input, |this: &mut Self, _, event, cx| match event {
            ComposerInputEvent::Submitted => this.on_submit(cx),
            ComposerInputEvent::SubmittedNow => this.on_submit_now(cx),
            ComposerInputEvent::SubmittedQueue => this.on_submit_queue(cx),
            ComposerInputEvent::Edited | ComposerInputEvent::CursorMoved => {
                this.on_input_edited(cx)
            }
            ComposerInputEvent::ViewportChanged => cx.notify(),
            // The slash popup and the mention popup share the input's
            // completion key routing; they are mutually exclusive by token
            // shape (`/` at offset 0 vs `@` at a token boundary).
            ComposerInputEvent::MentionNavigate(delta) => {
                if this.slash.token.is_some() {
                    this.move_slash(*delta, cx)
                } else {
                    this.move_mention(*delta, cx)
                }
            }
            ComposerInputEvent::MentionAccept => {
                if this.slash.token.is_some() {
                    this.accept_slash(cx)
                } else {
                    this.accept_mention(cx)
                }
            }
            ComposerInputEvent::MentionDismiss => {
                if this.slash.token.is_some() {
                    this.dismiss_slash(cx)
                } else {
                    this.dismiss_mention(cx)
                }
            }
            ComposerInputEvent::PastedImages(images) => {
                this.stage_pasted_images(images.clone(), cx)
            }
            ComposerInputEvent::PastedPaths(paths) => this.add_paths(paths.clone(), cx),
            ComposerInputEvent::PreviewImage(path) => {
                this.preview_path_pending = Some(path.clone());
                cx.notify();
            }
        });
        let current_key = state.read(cx).selected_chat.clone().unwrap_or_default();
        let mut composer = Self {
            state,
            input,
            pickers,
            drafts: HashMap::new(),
            path_refs: HashMap::new(),
            pasting: HashMap::new(),
            preview_path_pending: None,
            preview: None,
            viewer_close_sub: None,
            preview_focus_pending: false,
            picker_task: None,
            mention_task: None,
            mention: FileMentionState::default(),
            slash_task: None,
            slash_skills_task: None,
            slash: SlashState::default(),
            slash_cache: HashMap::new(),
            slash_scroll: gpui::ScrollHandle::new(),
            mention_scroll: gpui::ScrollHandle::new(),
            popup_bar: crate::popover::MenuScrollbarState::default(),
            current_key,
            plan_mode_draft: false,
            sending: false,
            failed_submissions: std::collections::HashMap::new(),
            failure: None,
            send_target: None,
            wizard: None,
            wizard_focus: cx.focus_handle(),
            approval_bar: None,
            approval_bar_focus: cx.focus_handle(),
            answered_approvals: HashSet::new(),
            approval_bar_focus_pending: false,
            queue_edit: None,
            queue_task: None,
            queue_busy: false,
            queue_pending_since: None,
            queue_pending_grace_task: None,
            queue_drag: None,
            queue_scroll: gpui::UniformListScrollHandle::new(),
            answered_requests: HashSet::new(),
            failure_key: None,
            interrupt_arm: None,
            action_task: None,
            advance_task: None,
            send_task: None,
            expanded_mode: false,
            flip_epoch: 0,
            compact_capacity: 0.0,
            expanded_anchor: 0.0,
            last_seen_width: 0.0,
            last_available_width: None,
            width_changed_at: None,
            settle_task: None,
            flip_morph: None,
            last_rendered_height: 0.0,
            morph_clock: Instant::now(),
            route_snap_until: None,
            _observe: observe,
            _pickers_observe: pickers_observe,
            _input_events: input_events,
        };
        // Dev knob: pre-stage path references (drop/paste can't be
        // synthesized on a rig) — `HOLT_ATTACH=/path/a.png[,/path/b.png]`,
        // and `HOLT_ATTACH_PREVIEW=1` boots with the first image's viewer
        // open (focus lands on the first render).
        if let Ok(spec) = std::env::var("HOLT_ATTACH") {
            let refs: Vec<PathRef> = spec
                .split(',')
                .filter(|s| !s.trim().is_empty())
                .filter_map(|path| {
                    match crate::path_refs::bind(std::path::Path::new(path.trim())) {
                        Ok(reference) => Some(reference),
                        Err(err) => {
                            tracing::warn!(%path, error = %err, "HOLT_ATTACH bind failed");
                            None
                        }
                    }
                })
                .collect();
            if std::env::var("HOLT_ATTACH_PREVIEW").is_ok_and(|v| v == "1") {
                composer.preview_focus_pending = true;
            }
            if !refs.is_empty() {
                composer
                    .path_refs
                    .entry(composer.current_key.clone())
                    .or_default()
                    .extend(refs);
            }
        }
        composer
    }

    /// Open the zoomable viewer over `targets[index]` (the draft's images).
    /// The composer subscribes to its Closed event to restore focus.
    pub(super) fn open_viewer(
        &mut self,
        targets: Vec<ViewerTarget>,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let state = self.state.clone();
        let viewer = cx.new(|cx| ImageViewer::open(state, targets, index, cx));
        window.focus(&viewer.focus_handle(cx), cx);
        self.viewer_close_sub = Some(cx.subscribe_in(
            &viewer,
            window,
            |this, _, _: &ImageViewerEvent, window, cx| {
                this.preview = None;
                // Hand focus back to the input so typing (and the next
                // Escape) lands where it did before the viewer opened.
                let input_focus = this.input.read(cx).focus_handle.clone();
                window.focus(&input_focus, cx);
                cx.notify();
            },
        ));
        self.preview = Some(viewer);
        cx.notify();
    }

    /// Capture-knob passthrough (`HOLT_OPEN_DIALOG=model`): open the
    /// combined provider/model menu.
    pub fn open_model_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.pickers
            .update(cx, |pickers, cx| pickers.open_model_menu(window, cx));
    }

    pub fn is_sending(&self) -> bool {
        self.sending
    }

    /// Test-only draft access: the shell tests assert that view actions
    /// (opening the working-tree diff from Chat Controls) leave the Composer
    /// draft byte-identical. The `input` entity is private — these two
    /// helpers are the whole production-facing surface of that check.
    #[cfg(test)]
    pub(crate) fn test_draft(&self, cx: &App) -> String {
        self.input.read(cx).text().to_string()
    }

    #[cfg(test)]
    pub(crate) fn test_set_draft(&mut self, text: &str, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.set_text(text, cx));
    }

    /// Return a rewound message's text to its per-chat composer draft after
    /// the rewind applied: the body lands in the input (or its inactive-chat
    /// stash) and either attachment trailer returns as staged chips. Never
    /// overwrite text or chips the user added while the confirm was in flight.
    pub fn refill_after_rewind(&mut self, chat_id: &str, text: &str, cx: &mut Context<Self>) {
        if text.is_empty() {
            return;
        }
        let on_chat = self.current_key == chat_id;
        let has_draft = if on_chat {
            !self.input.read(cx).text().is_empty()
        } else {
            self.drafts
                .get(chat_id)
                .is_some_and(|draft| !draft.is_empty())
        };
        let has_refs = self
            .path_refs
            .get(chat_id)
            .is_some_and(|references| !references.is_empty());
        if has_draft || has_refs {
            return;
        }

        // Current sends use the quoted Referenced paths trailer. Older
        // transcripts used unquoted Attached images; both restore to the same
        // structured PathRefs so a resend uses the current transport.
        let (body, references) = {
            let (body, lifted) = crate::path_refs::split_sent_references(text);
            let parsed = crate::attachments::parse_user_message_images(&body);
            let references = parsed
                .attachments
                .into_iter()
                .map(|attachment| (attachment.path, false))
                .chain(
                    lifted
                        .into_iter()
                        .map(|reference| (reference.path, reference.is_dir)),
                )
                .collect::<Vec<_>>();
            (parsed.text, references)
        };
        if !references.is_empty() {
            let staged = self.path_refs.entry(chat_id.to_string()).or_default();
            for (path, is_dir) in references {
                let path = std::path::PathBuf::from(path);
                // A managed name is a uuid stem (the engine's staged images);
                // everything else is picker-bound and not reclaimable as an
                // image. Restored paths are not re-bound: rewind must preserve
                // the exact target even if it no longer exists on disk.
                let managed = !is_dir
                    && path
                        .file_stem()
                        .and_then(|stem| stem.to_str())
                        .is_some_and(|stem| uuid::Uuid::parse_str(stem).is_ok());
                crate::path_refs::push_unique(
                    staged,
                    crate::path_refs::PathRef {
                        id: uuid::Uuid::new_v4().to_string(),
                        path,
                        is_dir,
                        managed,
                    },
                );
            }
        }
        if on_chat {
            self.input.update(cx, |input, cx| input.set_text(body, cx));
        } else if body.is_empty() {
            self.drafts.remove(chat_id);
        } else {
            self.drafts.insert(chat_id.to_string(), body);
        }
        cx.notify();
    }
    fn render_input_with_completion(&self) -> gpui::Div {
        div().relative().child(self.input.clone())
    }
    fn on_state_changed(&mut self, cx: &mut Context<Self>) {
        let (key, pending) = {
            let s = self.state.read(cx);
            (
                s.selected_chat.clone().unwrap_or_default(),
                pending_input_request(&s.transcript),
            )
        };

        // Draft swap on chat navigation — the input entity itself survives.
        if key != self.current_key {
            let old_text = self.input.read(cx).text().to_string();
            if old_text.is_empty() {
                self.drafts.remove(&self.current_key);
            } else {
                self.drafts.insert(self.current_key.clone(), old_text);
            }
            let draft = self.drafts.get(&key).cloned().unwrap_or_default();
            self.current_key = key;
            // `failure` deliberately survives navigation: chat-scoped
            // failures render only under their own chat (see `failure_key`),
            // so switching away and back must not erase the one visible
            // trace of a failed send.
            self.wizard = None;
            self.queue_edit = None;
            self.queue_drag = None;
            self.interrupt_arm = None;
            // Attachments stay stashed under their chat key (the map swap IS
            // the navigation); only the transient chrome resets.
            self.preview = None;
            self.reset_mention(None, cx);
            // Route changes snap (round 5/6): a mode difference between the
            // old and new session's composer must not glide across
            // navigation. Killing the in-flight morph here isn't enough —
            // the nav-driven flip only commits AFTER the swapped draft has
            // been re-measured, one or two renders later, so the whole
            // window snaps (see ROUTE_SNAP_MS).
            self.flip_morph = None;
            self.last_rendered_height = 0.0;
            self.route_snap_until = Some(Instant::now() + Duration::from_millis(ROUTE_SNAP_MS));
            self.input.update(cx, |input, cx| input.set_text(draft, cx));
        }

        // The arm clears when the Turn ends (CONTEXT.md), not merely when
        // its window would lapse on the next press: a queued Turn starting
        // inside the confirm window must need two fresh presses, never
        // inherit the previous run's armed confirmation.
        if self.interrupt_arm.is_some() && !self.run_live(cx) {
            self.interrupt_arm = None;
        }

        // Question panel lifecycle (wizard state cached per request id).
        match pending {
            Some((request_id, questions)) if !self.answered_requests.contains(&request_id) => {
                let same = self
                    .wizard
                    .as_ref()
                    .is_some_and(|w| w.request_id == request_id);
                if !same {
                    self.reset_mention(None, cx);
                    self.wizard = Some(Wizard::new(request_id, questions));
                    self.advance_task = None;
                    // The shared input becomes the panel's free-text override.
                    self.input.update(cx, |input, cx| {
                        input.set_placeholder(t!("composer_input.placeholder.wizard_pick"), cx)
                    });
                }
            }
            _ => {
                if let Some(wizard) = self.wizard.as_ref() {
                    // LATCH (original composer.tsx `inputLatch`): a transient
                    // fold/sync blip — or a steer appended behind the
                    // streaming entry — must not unmount the panel and lose
                    // the user's picks. Release only on explicit resolution
                    // (here or on another device) or when a NON-EMPTY
                    // transcript shows the question superseded (a newer
                    // assistant entry took over). Never on run death: the
                    // question stays answerable until answered — the engine
                    // delivers a dead run's answer as a resumed turn.
                    let transcript = self.state.read(cx).transcript.clone();
                    let released = input_request_resolved(&transcript, &wizard.request_id)
                        || (!transcript.is_empty()
                            && !self.answered_requests.contains(&wizard.request_id));
                    if released {
                        self.wizard = None;
                        self.advance_task = None;
                        self.input.update(cx, |input, cx| {
                            input.set_placeholder(t!("composer_input.placeholder.idle"), cx)
                        });
                    }
                }
            }
        }

        // Approval bar lifecycle (the wizard's takeover pattern, keyed per
        // approval id): a pending approval — a confirm-changes gate
        // (ADR-permission-modes-gate-mutations-no-os-sandbox) or a submitted plan (ADR-plan-mode-is-an-independent-approval-checkpoint) — takes over the
        // composer; the wizard, when also live, wins the surface.
        let pending = {
            let s = self.state.read(cx);
            PendingApproval::from_transcript(&s.transcript)
        };
        let pending_id = pending.as_ref().map(|p| p.id().to_string());
        // Answered approvals the doc caught up with leave the suppression
        // set.
        self.answered_approvals
            .retain(|id| pending_id.as_ref() == Some(id));
        match pending {
            Some(p) if !self.answered_approvals.contains(p.id()) => {
                let same = self
                    .approval_bar
                    .as_ref()
                    .is_some_and(|bar| bar.id == p.id());
                if !same && self.wizard.is_none() {
                    self.reset_mention(None, cx);
                    let prompt = p.prompt();
                    let pages = match &p {
                        PendingApproval::Question { questions, .. } => questions.len(),
                        _ => 1,
                    };
                    self.approval_bar =
                        Some(ApprovalBar::new(p.id().to_string(), prompt.kind, pages));
                    self.approval_bar_focus_pending = true;
                    // The shared input becomes the bar's note row.
                    self.input.update(cx, |input, cx| {
                        input.set_placeholder(prompt.note_placeholder, cx)
                    });
                }
            }
            _ => {
                if self.approval_bar.take().is_some() {
                    self.input.update(cx, |input, cx| {
                        input.set_placeholder(t!("composer_input.placeholder.idle"), cx)
                    });
                }
            }
        }
        // The idle prompt says what typing does while a goal loop runs
        // (ADR-goal-mode-verified-loop-at-turn-settle): a message steers it — the loop judges again once the
        // reply settles — and the stop is one directive away. The wizard and
        // the approval bar own the input while they are up.
        if self.wizard.is_none() && self.approval_bar.is_none() {
            let idle = match crate::goal::loop_phase(self.state.read(cx)) {
                Some(
                    crate::goal::LoopPhase::Starting
                    | crate::goal::LoopPhase::Working
                    | crate::goal::LoopPhase::Checking
                    | crate::goal::LoopPhase::Queued,
                ) => t!("composer_input.placeholder.goal"),
                _ => t!("composer_input.placeholder.idle"),
            };
            if self.input.read(cx).placeholder().as_ref() != idle.as_ref() {
                self.input
                    .update(cx, |input, cx| input.set_placeholder(idle, cx));
            }
        }
        cx.notify();
    }
}

/// Focus lands on the prompt input (window-level focus fallbacks — e.g. after
/// the focused terminal panel is hidden — route here).
impl Focusable for Composer {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}
impl Render for Composer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx).clone();
        let wizard_active = self.wizard.is_some();
        let approval_bar_active = self.approval_bar.is_some();
        if self.mention.token.is_some()
            && (wizard_active
                || approval_bar_active
                || !self.input.focus_handle(cx).is_focused(window))
        {
            self.reset_mention(None, cx);
        }
        // The slash popup does NOT join the blur reset (issue #86): a focus
        // hiccup mid-open (the Ctrl+N canvas's own focus race) used to tear
        // the popup down, swallowing the next row click. Clicking outside
        // the card dismisses it via the card's own mouse-down-out, and the
        // wizard/approval bars still win here.
        if self.slash.token.is_some() && (wizard_active || approval_bar_active) {
            self.reset_slash(None, cx);
        }
        let mode = self.button_mode(cx);
        let (text_width, has_newline, content_height, last_width, epoch) = {
            let input = self.input.read(cx);
            (
                input.measured_text_width(),
                input.has_newline(),
                input.measured_content_height(),
                input.last_width,
                input.layout_epoch,
            )
        };
        let now = Instant::now();
        // Only measurements taken *after* the last flip may drive the next one
        // (at most one flip per layout pass — a flip invalidates the widths).
        let measured_since_flip = epoch > self.flip_epoch && last_width > 0.0;
        if measured_since_flip {
            // A same-mode width change is an interactive window/pane resize:
            // defer collapse until sizes settle for RESIZE_SETTLE_MS. Expansion
            // remains live so compact controls never squeeze the input away.
            if self.last_seen_width > 0.0 && (last_width - self.last_seen_width).abs() > 0.5 {
                self.width_changed_at = Some(now);
            }
            self.last_seen_width = last_width;
            if self.expanded_mode {
                if self.expanded_anchor <= 0.0 {
                    self.expanded_anchor = last_width;
                }
            } else {
                // The compact pill's content box is the layout-stable capacity
                // both thresholds measure against.
                self.compact_capacity = last_width - 8.0;
            }
        }
        let resizing = self
            .width_changed_at
            .is_some_and(|t| now.duration_since(t) < Duration::from_millis(RESIZE_SETTLE_MS));
        if resizing && self.settle_task.is_none() {
            // Re-evaluate once the settle window has passed.
            self.settle_task = Some(cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(RESIZE_SETTLE_MS + 20))
                    .await;
                this.update(cx, |composer, cx| {
                    composer.settle_task = None;
                    cx.notify();
                })
                .ok();
            }));
        }
        // Layout-stable compact capacity: measured directly while compact;
        // while expanded, the learned value shifted by any container resize
        // (the expanded input width tracks the container 1:1).
        let capacity = if !self.expanded_mode {
            if last_width > 0.0 {
                last_width - 8.0
            } else {
                f32::MAX // before first measure default to compact
            }
        } else if self.compact_capacity > 0.0 {
            if self.expanded_anchor > 0.0 && last_width > 0.0 {
                self.compact_capacity + (last_width - self.expanded_anchor)
            } else {
                self.compact_capacity
            }
        } else {
            f32::MAX
        };
        let next = composer_flip(
            self.expanded_mode,
            text_width,
            capacity,
            has_newline,
            resizing,
        );
        let committed_flip = next != self.expanded_mode && measured_since_flip;
        if committed_flip {
            self.expanded_mode = next;
            self.flip_epoch = epoch;
            self.expanded_anchor = 0.0;
            // The mode change moves the input width; don't read that jump as
            // an interactive resize.
            self.last_seen_width = 0.0;
        }
        // New chats render expanded regardless of `expanded_mode` (see below),
        // so a mode flip there changes nothing visible — never morph it.
        let new_chat = self.state.read(cx).selected_chat.is_none();
        // Morph clock in ms; dividing by the measurement knob stretches the
        // timeline exactly like shell.rs eval_tween's scaled duration.
        let now_ms = self.morph_clock.elapsed().as_secs_f32() * 1000.0 / motion::speed_scale();
        let route_snap = self
            .route_snap_until
            .is_some_and(|until| Instant::now() < until);
        self.flip_morph = flip_morph_step(
            self.flip_morph,
            committed_flip && !new_chat,
            self.last_rendered_height,
            now_ms,
            motion::reduced_motion(cx),
            route_snap,
        );
        let expanded = self.expanded_mode;

        // The engine's storage failure for this chat is live state, not an
        // action's result: it renders from the queue snapshot every frame and
        // takes the notice slot, because an action failure underneath it (a
        // send refused by the same broken disk) would only repeat its text
        // (ADR-storage-errors-surface-outside-the-queue).
        let storage_notice = self
            .state
            .read(cx)
            .message_queue
            .as_ref()
            .and_then(|queue| queue.storage_error.clone())
            .map(|error| {
                FailureNotice::storage(t!("composer_input.banner.storage", error = error))
            });
        // Chat-scoped failures render only under their own chat; a global
        // failure (no key) renders everywhere.
        let send_target: Option<SharedString> = self
            .send_target
            .as_ref()
            .filter(|(key, _)| key == &self.current_key)
            .map(|(_, text)| text.clone());
        let failure = storage_notice
            .or_else(|| {
                self.failure.clone().filter(|_| {
                    self.failure_key
                        .as_ref()
                        .is_none_or(|key| *key == self.current_key)
                })
            })
            .or_else(|| {
                (!self.sending && self.failed_submissions.contains_key(&self.current_key))
                    .then(|| t!("composer_input.banner.delivery_unconfirmed").into())
            });
        // Composer honesty: when the delivery path is degraded, say UP FRONT
        // that a send will queue (a durable local write delivered on
        // reconnect) instead of letting the button imply instant delivery.
        let queue_notice: Option<(SharedString, bool)> = {
            use holt_proto::ConnectivityState as S;
            let state = self.state.read(cx);
            let degraded = match state.selected_chat.as_deref() {
                Some(id) => state.chat_delivery_degraded(id),
                // New-chat canvas: judge by the connection itself.
                None => matches!(state.connectivity.state, S::Offline | S::Reconnecting),
            };
            let offline = state.connectivity.state == S::Offline;
            degraded.then(|| {
                let text: SharedString = if offline {
                    t!("composer_input.banner.offline").into()
                } else {
                    t!("composer_input.banner.recovering").into()
                };
                (text, offline)
            })
        };
        // Centered composer column (holt `mx-auto w-full max-w-3xl`).
        let container = div()
            .debug_selector(|| "composer-column".into())
            .w_full()
            .max_w(px(COMPOSER_MAX_WIDTH))
            .mx_auto()
            .flex()
            .flex_col()
            .gap(px(Theme::SPACE_SM))
            .px(px(Theme::SPACE_LG))
            .pb(px(Theme::SPACE_LG))
            // The column floats over the transcript viewport (shell.rs's
            // underlay): don't let clicks/hover fall through to the rows
            // scrolling behind it. Wheel events still chain — the input
            // swallows them itself when its content is scrollable.
            .block_mouse_except_scroll()
            // Raw Escape (no popup/dialog consumed it) = interrupt the
            // running Turn while an Approval gates it (ADR-permission-modes-gate-mutations-no-os-sandbox).
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                this.on_escape(event, cx);
            }))
            .when_some(failure, |el, message| {
                // holt composer.tsx `Notice` (matches the transcript
                // ErrorChip palette): `flex items-start gap-2 rounded-xl
                // border px-3 py-2 text-[12px] leading-snug` with a 14px
                // DangerTriangle — a subtle tinted wash, not a bare red
                // stroke. Amber for the offline-ish case (engine not
                // connected), red for send/run failures. Click dismisses.
                // The typed flag decides: the text snapshot froze the
                // locale it was written in, so comparing it against the
                // live catalog would mis-file the notice after a language
                // switch (amber would degrade to red).
                let offline = message.engine_not_connected;
                let storage = message.storage;
                // Copied out so the `move` listeners below capture no `self`.
                let held_here = self.failed_submissions.contains_key(&self.current_key);
                let (border_c, wash, text_c) = if offline {
                    let amber = theme.warning; // amber-400
                    let amber_200 = theme.warning_muted;
                    (
                        amber.opacity(0.16),
                        amber.opacity(0.05),
                        amber_200.opacity(0.9),
                    )
                } else {
                    let danger = theme.danger; // red-400
                    let red_300 = theme.danger_muted;
                    (
                        danger.opacity(0.16),
                        danger.opacity(0.05),
                        red_300.opacity(0.9),
                    )
                };
                el.child(
                    div()
                        .id("composer-failure")
                        .debug_selector(|| "composer-failure".into())
                        .mx(px(4.0))
                        .mt(px(6.0))
                        .flex()
                        .items_start()
                        .gap(px(8.0))
                        .rounded(px(12.0))
                        .border_1()
                        .border_color(border_c)
                        .bg(wash)
                        .px(px(12.0))
                        .py(px(8.0))
                        .text_size(crate::typography::ui_rems(12.0))
                        .line_height(crate::typography::ui_rems(16.0))
                        .text_color(text_c)
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            // A storage notice is the engine's to clear; a held
                            // submission keeps its box for the resend.
                            if storage || held_here {
                                return;
                            }
                            this.failure = None;
                            this.failure_key = None;
                            cx.notify();
                        }))
                        .child(
                            crate::icons::icon(crate::icons::DANGER_TRIANGLE)
                                .size(px(14.0))
                                .mt(px(2.0))
                                .text_color(text_c),
                        )
                        .child(div().min_w_0().flex_1().child(message.text))
                        .when(storage || held_here, |el| {
                            el.child(
                                div()
                                    .id("retry-message")
                                    .debug_selector(|| "retry-message".into())
                                    .role(gpui::Role::Button)
                                    .aria_label(if storage {
                                        t!("composer_input.queue.resume_aria")
                                    } else {
                                        t!("composer_input.banner.retry_aria")
                                    })
                                    .focusable()
                                    .px_2()
                                    .cursor_pointer()
                                    .hover(|el| el.bg(theme.glass_hover()))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        // The storage notice's button is
                                        // Continue: the save it attempts is
                                        // what clears the failure.
                                        if storage {
                                            this.resume_queue(cx);
                                        } else {
                                            this.retry_submission(cx);
                                        }
                                    }))
                                    .on_key_down(cx.listener(
                                        move |this, event: &gpui::KeyDownEvent, _, cx| {
                                            if matches!(
                                                event.keystroke.key.as_str(),
                                                "enter" | "space"
                                            ) {
                                                cx.stop_propagation();
                                                if storage {
                                                    this.resume_queue(cx);
                                                } else {
                                                    this.retry_submission(cx);
                                                }
                                            }
                                        },
                                    ))
                                    .child(t!("composer_input.banner.retry")),
                            )
                        }),
                )
            })
            .when_some(send_target, |el, notice| {
                el.child(
                    div()
                        .id("composer-send-target")
                        .debug_selector(|| "composer-send-target".into())
                        .mx(px(8.0))
                        .mt(px(6.0))
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .text_size(crate::typography::ui_rems(11.0))
                        .line_height(crate::typography::ui_rems(14.0))
                        .text_color(theme.text_faint)
                        .child(div().size(px(5.0)).rounded_full().bg(theme.text_faint))
                        .child(div().min_w_0().truncate().child(notice)),
                )
            })
            .when_some(queue_notice, |el, (notice, offline)| {
                // Not a warning box (v0.2.12 feedback: the amber Notice read
                // as an error and flashed on every blip — pre-grace). One
                // quiet caption line, amber dot only for hard offline; it
                // clears itself the moment the path heals.
                let dot = if offline {
                    theme.warning
                } else {
                    theme.text_faint
                };
                el.child(crate::motion::fade_in(
                    "composer-queue-notice",
                    div()
                        .id("composer-queue-notice")
                        .mx(px(8.0))
                        .mt(px(6.0))
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .text_size(crate::typography::ui_rems(11.0))
                        .line_height(crate::typography::ui_rems(14.0))
                        .text_color(theme.text_faint)
                        .child(div().size(px(5.0)).rounded_full().bg(dot))
                        .child(div().min_w_0().truncate().child(notice)),
                ))
            })
            // Blocked-by-setup explanation (issue #71): a fresh install with
            // no provider key leaves the send button dimmed and Enter dead —
            // say why, and deep-link to Settings → Providers instead of the
            // default section.
            .when(
                !self.sending
                    && !self.failed_submissions.contains_key(&self.current_key)
                    && self.pickers.read(cx).send_setup_block(cx).is_some(),
                |el| {
                    // Blocked-by-setup explanations (issue #71, review): no
                    // keyed provider deep-links to Settings → Providers; a
                    // provider without a model opens the model menu — the
                    // dimmed send button otherwise has no explanation in
                    // either case.
                    let needs_provider = self.pickers.read(cx).send_setup_block(cx) == Some(true);
                    let caption = if needs_provider {
                        t!("composer_input.failure.configure_provider")
                    } else {
                        t!("composer_input.failure.choose_model")
                    };
                    el.child(crate::motion::fade_in(
                        "composer-setup-notice",
                        div()
                            .id("composer-setup-notice")
                            .mx(px(8.0))
                            .mt(px(6.0))
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .text_size(crate::typography::ui_rems(11.0))
                            .line_height(crate::typography::ui_rems(14.0))
                            .text_color(theme.text_faint)
                            // The model case's whole row opens the model
                            // menu; the provider case's button deep-links.
                            .when(!needs_provider, |el| el.cursor_pointer())
                            .on_click(cx.listener(|this, _, window, cx| {
                                if this.pickers.read(cx).send_setup_block(cx) == Some(false) {
                                    this.open_model_menu(window, cx);
                                }
                            }))
                            .child(div().min_w_0().truncate().child(caption))
                            .when(needs_provider, |el| {
                                el.child(
                                    div()
                                        .id("composer-setup-open")
                                        .role(gpui::Role::Button)
                                        .aria_label(t!(
                                            "pickers_dialogs.provider_model.configure_provider"
                                        ))
                                        .focusable()
                                        .flex_none()
                                        .px(px(6.0))
                                        .py(px(2.0))
                                        .rounded(px(6.0))
                                        .cursor_pointer()
                                        .text_color(theme.text_muted)
                                        .hover(|s| s.bg(theme.glass_hover()).text_color(theme.text))
                                        .on_click(cx.listener(|_this, _, _, cx| {
                                            cx.emit(ComposerEvent::OpenProviderSetup);
                                        }))
                                        .child(t!(
                                            "pickers_dialogs.provider_model.configure_provider"
                                        )),
                                )
                            }),
                    ))
                },
            );

        if wizard_active {
            let wizard = self.render_wizard(cx);
            return container.child(motion::fade_quick("composer-wizard", div().child(wizard)));
        }
        // A pending confirm-changes gate takes over the composer next
        // (ADR-permission-modes-gate-mutations-no-os-sandbox): the approval bar answers it in the composer's place.
        if let Some(bar) = self.render_approval_bar(&theme, window, cx) {
            // The bar's own focus handle owns the keyboard by default —
            // with the shared input focused, its caret bindings would eat
            // the arrows before this panel ever saw them.
            if std::mem::take(&mut self.approval_bar_focus_pending) {
                window.focus(&self.approval_bar_focus, cx);
            }
            return container.child(motion::fade_quick(
                "composer-approval-bar",
                // The tall option list reads as glued to the window edge
                // with only the container's padding — lift it a step.
                div().mb(px(Theme::SPACE_MD)).child(bar),
            ));
        }

        // New chats always use the expanded layout: the repo/branch pickers
        // need the full-width actions row (holt composer-actions.tsx
        // `mustExpand = isNew || …`).
        let expanded = expanded || new_chat;

        // Committed-height morph: the layout below is already the NEW mode's;
        // only the pill's height (and the entrance fade/text glide driven by
        // `morph_t`) animates. Steady state renders exactly the target.
        // The staged strip (thumbnails + chips) adds its wrap height to the
        // pill in BOTH modes (it sits above the input row).
        let strip_width_hint = if last_width > 0.0 { last_width } else { 720.0 };
        let refs = self.staged_refs();
        let thumb_count = refs
            .iter()
            .filter(|reference| {
                !reference.is_dir && crate::images::is_image_path(&reference.path.to_string_lossy())
            })
            .count();
        let chip_count = refs.len() - thumb_count;
        let ref_strip_h = path_ref_strip_height(thumb_count, chip_count, strip_width_hint);
        let comment_strip_h = comment_strip_height(self.staged_comments(cx).len());
        let base_height = if expanded {
            composer_total_height(content_height)
        } else {
            COMPACT_TOTAL_HEIGHT
        };
        let target_height = base_height + ref_strip_h + comment_strip_h;
        let (pill_height, morph_t, morphing) = match self.flip_morph {
            Some(m) if !m.done(now_ms) => {
                (m.height(target_height, now_ms), m.progress(now_ms), true)
            }
            _ => (target_height, 1.0, false),
        };
        if !morphing {
            self.flip_morph = None;
        } else {
            // Manual tween drive: keep frames coming (shell.rs motion_active).
            window.request_animation_frame();
        }
        self.last_rendered_height = pill_height;

        let send_button = self.render_send_button(mode, cx);
        // Attach button — opens the native image picker (the original's hidden
        // `<input type=file accept="image/*" multiple>`); paste/drop also feed
        // the same strip. The parent action cluster owns the spacing: adding a
        // second margin here made the picker→attachment gap twice as wide as
        // attachment→send and made the paperclip look detached.
        let attach = div()
            .id("composer-attach")
            .size(px(28.0))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .cursor_pointer()
            // holt composer-actions.tsx attach: `transition-colors`.
            .bg(motion::hover_blend(
                "composer-attach",
                gpui::transparent_black(),
                crate::theme::ink(0.10),
            ))
            .on_hover(motion::hover_listener("composer-attach"))
            .on_click(cx.listener(|this, _, _, cx| this.open_file_picker(cx)))
            .child(
                crate::icons::icon(crate::icons::PAPERCLIP)
                    .size(px(16.0))
                    // The source path's painted bounds are centered at x=11
                    // inside a 24px viewbox. Correct that optical offset while
                    // keeping the 28px hit target geometrically centered.
                    .relative()
                    .left(px(1.0))
                    .text_color(theme.text_muted),
            );
        // Staged strip (thumbnails + chips), above the input inside the
        // pill in both modes.
        let ref_strip = self.render_path_ref_strip(&theme, cx);
        let comments_chip = self.render_comments_chip(&theme, cx);

        // The pill keeps its input tint but no outline (user request), and
        // the fill is opaque: the transcript scrolls underneath and must not
        // show through. The 1px border stays in the layout, unpainted: the
        // height math (`PILL_BORDER_V`) and the compact↔expanded morph
        // anchors (`morph.rs`) are derived from it.
        let pill_bg = crate::theme::flatten(theme.input_glass_bg(), theme.bg);
        let pill = div()
            .rounded(px(26.0))
            .bg(pill_bg)
            .border_1()
            .border_color(theme.border.opacity(0.0))
            .when(!theme.is_frost(), |el| el.shadow_lg());
        // The pill's bottom edge is stationary on screen (the composer sits at
        // the bottom of the shell column; growth moves the TOP edge), so the
        // controls pin to the bottom and only the text glides with the reveal
        // (round-9 follow-up: the send/attach/chips must not ride the height,
        // and none of them fade — the full cluster stays visible throughout).
        let cluster_dy = morph_cluster_dy(morph_t);
        let body = if expanded {
            // Expanded: textarea on top (`px-4 pb-1 pt-4`), actions row
            // (`px-3 pb-2.5 pt-1`, h-8 chips → 46px) ABSOLUTE at the pill's
            // stationary bottom — constant screen-y through the morph, with
            // the 2.5px compact↔expanded centering delta gliding out. The
            // text container is laid out at TARGET size (committed layout
            // never reflows mid-tween — the caret can't jump); its top pad
            // eases 12→16 so the first line glides from its compact resting
            // place. The whole control cluster stays at full alpha — chips,
            // attach and send are all (near-)stationary on the bottom anchor.
            let text_pt = morph_text_pad(morph_t);
            pill.h(px(pill_height))
                .overflow_hidden()
                .relative()
                .flex()
                .flex_col()
                .children(comments_chip)
                .children(ref_strip)
                .child(
                    div()
                        .h(px(
                            (base_height - PILL_BORDER_V - ACTIONS_ROW_HEIGHT).max(0.0)
                        ))
                        .px(px(16.0))
                        .pt(px(text_pt))
                        .pb(px(4.0))
                        .child(self.render_input_with_completion()),
                )
                .child(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .bottom(px(-cluster_dy))
                        .h(px(ACTIONS_ROW_HEIGHT))
                        .flex()
                        .flex_row()
                        .items_center()
                        // Shared group geometry (see CLUSTER_X_DELTA): the
                        // attachment belongs to the utility pickers, while
                        // Send has a larger structural separation.
                        .gap(px(ACTION_PRIMARY_GAP))
                        .pl(px(12.0))
                        .pr(px(morph_cluster_inset(true, morph_t)))
                        .pt(px(4.0))
                        .pb(px(10.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_end()
                                .gap(px(ACTION_UTILITY_GAP))
                                .child(self.pickers.clone())
                                .child(attach),
                        )
                        .child(send_button),
                )
        } else {
            // Compact pill: input and the actions cluster on one 47px line
            // (`py-3 pl-4 pr-2` textarea, `gap-2 py-1.5 pl-1 pr-2` cluster;
            // the 22.75px line centers to the same 12px inset as `py-3`).
            // The row is BOTTOM-justified: during the collapse morph the pill
            // top sweeps down over a stationary row, the text walks down from
            // its expanded resting place via a decaying relative offset, and
            // the whole inline cluster (chips + attach/send) holds its spot at
            // full alpha (2.5px centering delta gliding in).
            let text_glide = match self.flip_morph {
                Some(m) if morphing => collapse_text_glide(m.from, morph_t),
                _ => 0.0,
            };
            pill.h(px(pill_height))
                .overflow_hidden()
                .flex()
                .flex_col()
                .justify_end()
                .children(comments_chip)
                .children(ref_strip)
                .child(
                    div()
                        .h(px(COMPACT_TOTAL_HEIGHT - PILL_BORDER_V))
                        .flex()
                        .flex_row()
                        .items_center()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .pl(px(16.0))
                                .pr(px(8.0))
                                .relative()
                                .top(px(-text_glide))
                                .child(self.render_input_with_completion()),
                        )
                        .child(
                            div()
                                .flex_none()
                                .flex()
                                .flex_row()
                                .items_center()
                                // Same utility/primary grouping as expanded;
                                // the right inset alone glides 12→8.
                                .gap(px(ACTION_PRIMARY_GAP))
                                .pl(px(4.0))
                                .pr(px(morph_cluster_inset(false, morph_t)))
                                .relative()
                                .top(px(-cluster_dy))
                                .child(
                                    div()
                                        .flex_none()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(ACTION_UTILITY_GAP))
                                        .child(self.pickers.clone())
                                        .child(attach),
                                )
                                .child(send_button),
                        ),
                )
        };
        // New sessions: the TARGET row (project + branch chips) sits ABOVE
        // the pill, left-aligned like the checkout toolbar below it (user
        // request — moved off the canvas). Existing sessions name their
        // target in the titlebar instead.
        let container = if new_chat {
            let selectors = self
                .pickers
                .update(cx, |pickers, cx| pickers.render_target_selectors(cx));
            container.child(selectors)
        } else {
            container
        };
        let capability = self
            .pickers
            .read(cx)
            .selected_model(cx)
            .map(|m| m.image_capability)
            .unwrap_or_default();
        let has_images = !self.draft_image_targets(cx).is_empty();
        let container = container.when(has_images, |container| {
            let notice = match capability {
                holt_proto::ImageCapability::Unsupported => {
                    Some(t!("composer_input.banner.images_unsupported"))
                }
                holt_proto::ImageCapability::Unknown => {
                    Some(t!("composer_input.banner.images_unknown"))
                }
                holt_proto::ImageCapability::Supported => None,
            };
            container.children(notice.map(|text| {
                div()
                    .px(px(16.0))
                    .py(px(6.0))
                    .text_size(crate::typography::ui_rems(12.0))
                    .text_color(theme.text_muted)
                    .child(text)
            }))
        });
        // The file dropzone lives in the shell (the whole conversation column,
        // not just the pill — shell.rs `chat-dropzone`); drops land back here
        // via `add_paths`.
        // Keep the queue in normal flow so the shell's bottom-stack measurement
        // reserves its actual height from the transcript.
        let container = container.child(
            div()
                .w_full()
                .flex()
                .flex_col()
                .child(
                    div()
                        .w_full()
                        .px(px(20.0))
                        .child(self.render_message_queue(window, cx)),
                )
                .child(
                    div()
                        .relative()
                        // Tree-entry drops (ticket 09): a file or folder
                        // dragged from the File sidebar lands here as a path
                        // reference — the same staging the picker and OS-file
                        // drops use (bind to the live target, dedup, per-draft
                        // ownership). Internal drags never trigger the
                        // ExternalPaths veil above.
                        .rounded(px(26.0))
                        .drag_over::<crate::files::tree::TreeEntryDrag>(|style, _, _, _| {
                            style
                                .bg(crate::theme::wash(0.08))
                                .border_1()
                                .border_color(crate::theme::ink(0.18))
                        })
                        .on_drop::<crate::files::tree::TreeEntryDrag>(cx.listener(
                            |this, payload: &crate::files::tree::TreeEntryDrag, _, cx| {
                                this.add_paths(
                                    vec![std::path::PathBuf::from(payload.path.as_str())],
                                    cx,
                                );
                                cx.notify();
                            },
                        ))
                        .child(crate::layer::glass_layer(motion::fade_quick(
                            "composer-input",
                            body,
                        )))
                        // Both completion popups span the full pill width above it —
                        // the file-mention and slash tokens are mutually exclusive.
                        .children(self.render_file_mention_popup(&theme, cx))
                        .children(self.render_slash_popup(&theme, cx))
                        // The usage popover spans the pill too — mounted here so
                        // it sits flush above the composer instead of at the
                        // footer's ring chip.
                        .children(
                            self.pickers
                                .update(cx, |pickers, cx| pickers.take_context_usage_overlay(cx)),
                        ),
                ),
        );
        // Branch/worktree toolbar under the pill (t3code BranchToolbar): the
        // checkout-kind selector + ref picker for new sessions, read-only
        // labels once the session exists. Git spaces only.
        let footer = self
            .pickers
            .update(cx, |pickers, cx| pickers.render_footer(cx));
        let container = match footer {
            Some(footer) => container.child(footer),
            None => container,
        };
        crate::images::flush_evicted(Some(window), cx);
        if let Some(path) = self.preview_path_pending.take() {
            let targets = self.draft_image_targets(cx);
            if let Some(index) = targets.iter().position(|t| t.path == path) {
                self.open_viewer(targets, index, window, cx);
            }
        }
        if std::mem::take(&mut self.preview_focus_pending) && self.preview.is_none() {
            let targets: Vec<_> = self
                .staged_refs()
                .iter()
                .filter(|r| !r.is_dir && crate::images::is_image_path(&r.full_path()))
                .map(|r| ViewerTarget {
                    path: r.full_path().into(),
                    label: r.name().into(),
                })
                .collect();
            if !targets.is_empty() {
                self.open_viewer(targets, 0, window, cx);
            }
        }
        // The zoomable image viewer (a shared modal entity) — when open it
        // is the composer's whole tail.
        if let Some(viewer) = self.preview.clone() {
            if std::mem::take(&mut self.preview_focus_pending) {
                window.focus(&viewer.focus_handle(cx), cx);
            }
            return container.child(viewer);
        }
        container
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Modifiers, Render, point};
    use std::cell::Cell;
    use std::rc::Rc;

    /// The composer floats over the transcript viewport (shell.rs's
    /// underlay): clicks on its surface must not fall through to the rows
    /// scrolling behind it (a click on the pill opened the change-card file
    /// behind — user report).
    #[gpui::test]
    fn composer_blocks_clicks_to_content_behind_it(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| cx.set_global(Theme::default()));

        struct TestView {
            composer: Entity<Composer>,
            behind_clicks: Rc<Cell<usize>>,
        }

        impl Render for TestView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let behind_clicks = self.behind_clicks.clone();
                div()
                    .size_full()
                    .child(
                        div()
                            .id("behind")
                            .debug_selector(|| "behind".into())
                            .absolute()
                            .inset_0()
                            .on_click(move |_, _, _| {
                                behind_clicks.set(behind_clicks.get() + 1);
                            }),
                    )
                    .child(
                        div()
                            .absolute()
                            .inset_0()
                            .flex()
                            .flex_col()
                            .justify_end()
                            .child(
                                div()
                                    .flex_none()
                                    .debug_selector(|| "composer-block".into())
                                    .child(self.composer.clone()),
                            ),
                    )
            }
        }

        let behind_clicks = Rc::new(Cell::new(0));
        let clicks = behind_clicks.clone();
        let (view, visual) = cx.add_window_view(|_window, cx| {
            let state = cx.new(|_| AppState::new());
            let composer = cx.new(|cx| Composer::new(state, cx));
            TestView {
                composer,
                behind_clicks: clicks,
            }
        });
        // Force the first frame: a window only paints after a notify.
        view.update_in(&mut *visual, |_, _, cx| cx.notify());
        visual.run_until_parked();

        // A click on the composer's own surface must not reach behind it.
        let block = visual
            .debug_bounds("composer-block")
            .expect("composer renders");
        visual.simulate_click(block.center(), Modifiers::none());
        visual.run_until_parked();
        assert_eq!(behind_clicks.get(), 0);

        // Clear of the composer (window's top edge) the same click lands.
        let behind = visual.debug_bounds("behind").expect("behind renders");
        visual.simulate_click(
            point(behind.center().x, behind.top() + px(10.0)),
            Modifiers::none(),
        );
        visual.run_until_parked();
        assert_eq!(behind_clicks.get(), 1);
    }

    /// A storage failure is the engine's live state, not a queued message: it
    /// renders as the composer notice with Continue as its action, the queue
    /// panel stays down while nothing is queued, and the notice leaves with the
    /// next frame that reports the save succeeded
    /// (ADR-storage-errors-surface-outside-the-queue).
    #[gpui::test]
    fn a_storage_failure_renders_the_notice_and_continue_clears_it(cx: &mut gpui::TestAppContext) {
        use holt_rpc::methods;
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct Engine {
            calls: Mutex<Vec<(String, serde_json::Value)>>,
        }

        #[async_trait::async_trait]
        impl holt_rpc::RpcService for Engine {
            async fn handle(
                &self,
                method: &str,
                params: serde_json::Value,
            ) -> Result<holt_rpc::RpcReply, holt_rpc::RpcError> {
                if method != methods::CONTINUE_MESSAGE_QUEUE {
                    // The watches stay unsubscribed: the test seeds the queue
                    // snapshot itself instead of an empty frame replacing it.
                    return Err(holt_rpc::RpcError::UnknownMethod(method.to_owned()));
                }
                self.calls.lock().unwrap().push((method.to_owned(), params));
                holt_rpc::RpcReply::value(&serde_json::json!({}))
            }
        }

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let engine = Arc::new(Engine::default());
        let client = {
            let _guard = runtime.enter();
            holt_rpc::memory_client(engine.clone())
        };
        cx.update(|cx| cx.set_global(Theme::default()));

        struct TestView {
            composer: Entity<Composer>,
        }

        impl Render for TestView {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                div().size_full().child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .flex_col()
                        .justify_end()
                        .child(
                            div()
                                .flex_none()
                                .debug_selector(|| "composer-block".into())
                                .child(self.composer.clone()),
                        ),
                )
            }
        }

        let state = cx.new(|_| {
            let mut state = crate::state::AppState::new();
            state.chats.push(
                serde_json::from_value(serde_json::json!({
                    "id": "c", "deviceId": "d", "archived": false, "cwd": "/tmp",
                    "createdAt": "2026-10-10T00:00:00Z",
                    "config": { "provider": "openai", "model": "openai/gpt-5.4" },
                }))
                .unwrap(),
            );
            state.selected_chat = Some("c".into());
            state
        });
        state.update(cx, |state, cx| state.attach_test_engine(client, cx));
        let (view, visual) = cx.add_window_view(|_window, cx| {
            let composer = cx.new(|cx| Composer::new(state.clone(), cx));
            TestView { composer }
        });
        let drive = |visual: &mut gpui::VisualTestContext| {
            for _ in 0..8 {
                runtime.block_on(tokio::task::yield_now());
                visual.run_until_parked();
            }
        };
        view.update_in(&mut *visual, |_, _, cx| cx.notify());
        drive(visual);
        // The disk filled mid-settle: the queue is paused by the failure and
        // nothing is queued. Seeded after the watch pass above: an attached
        // engine with no watch frames would otherwise replace it with None.
        visual.update(|_, cx| {
            state.update(cx, |state, _| {
                state.message_queue = Some(
                    serde_json::from_value(serde_json::json!({
                        "pending": [],
                        "paused": true,
                        "storageError": "No space left on device (os error 28)"
                    }))
                    .unwrap(),
                );
            });
        });
        view.update_in(&mut *visual, |_, _, cx| cx.notify());
        visual.run_until_parked();

        // The failure is the notice's to show; the queue panel is not up for
        // an empty queue.
        assert!(
            visual.debug_bounds("message-queue").is_none(),
            "no queued work, no queue panel"
        );
        let notice = visual
            .debug_bounds("composer-failure")
            .expect("the storage failure renders as the notice");
        assert!(notice.size.height > px(0.0));

        // Continue is the notice's action.
        let retry = visual
            .debug_bounds("retry-message")
            .expect("the storage notice carries Continue");
        visual.simulate_click(retry.center(), Modifiers::none());
        drive(visual);
        let calls = engine.calls.lock().unwrap().clone();
        assert_eq!(
            calls,
            vec![(
                methods::CONTINUE_MESSAGE_QUEUE.to_owned(),
                serde_json::json!({ "chatId": "c" })
            )],
            "Continue reaches the engine for the chat"
        );

        // The save succeeded: the engine's next frame carries no failure, and
        // the notice goes with it.
        visual.update(|_, cx| {
            state.update(cx, |state, _| {
                let queue = state.message_queue.as_mut().unwrap();
                queue.paused = false;
                queue.storage_error = None;
            });
        });
        view.update_in(&mut *visual, |_, _, cx| cx.notify());
        visual.run_until_parked();
        assert!(
            visual.debug_bounds("composer-failure").is_none(),
            "a healed save clears the notice"
        );
    }

    /// Clicking a slash-menu row fills the command into the composer
    /// (issue #86 — a click used to be swallowed).
    #[gpui::test]
    fn slash_menu_click_inserts_the_command(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| cx.set_global(Theme::default()));

        struct TestView {
            composer: Entity<Composer>,
        }

        impl Render for TestView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .flex_col()
                        .justify_end()
                        .child(self.composer.clone()),
                )
            }
        }

        let (view, visual) = cx.add_window_view(|_window, cx| {
            let state = cx.new(|_| AppState::new());
            let composer = cx.new(|cx| Composer::new(state, cx));
            TestView { composer }
        });
        view.update_in(&mut *visual, |_, _, cx| cx.notify());
        visual.run_until_parked();

        // Type "/" — deliberately WITHOUT focusing the input: the render
        // pass no longer tears the popup down on a focus hiccup (issue #86,
        // the Ctrl+N canvas's focus race swallowed row clicks).
        view.update_in(&mut *visual, |view, _, cx| {
            view.composer.update(cx, |c, cx| {
                c.input.update(cx, |input, cx| input.set_text("/", cx));
                c.on_input_edited(cx);
                // The real command list comes from the provider's command
                // fetch; seed one directly — the harness has no engine.
                c.slash.candidates = vec![super::slash::SlashCandidate::Command {
                    name: "provider".into(),
                    description: String::new(),
                    input_hint: None,
                }];
                c.refilter_slash(cx);
            });
        });
        visual.run_until_parked();

        let row = visual
            .debug_bounds("slash-result-0")
            .expect("the slash popup renders rows");
        visual.simulate_click(row.center(), Modifiers::none());
        visual.run_until_parked();
        view.read_with(cx, |view, app| {
            let text = view.composer.read(app).input.read(app).text().to_string();
            assert_eq!(text, "/provider ", "the clicked command fills the input");
        });
    }

    /// Deleting the mode directive disarms the canvas draft (issue #86): a
    /// later unrelated send must not enter the mode by surprise.
    #[gpui::test]
    fn clearing_the_directive_text_disarms_the_mode_drafts(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| cx.set_global(Theme::default()));

        struct TestView {
            composer: Entity<Composer>,
        }

        impl Render for TestView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(self.composer.clone())
            }
        }

        let (view, visual) = cx.add_window_view(|_window, cx| {
            let state = cx.new(|_| AppState::new());
            let composer = cx.new(|cx| Composer::new(state, cx));
            TestView { composer }
        });

        // `/provider` on the canvas arms the draft.
        view.update_in(&mut *visual, |view, _, cx| {
            view.composer.update(cx, |c, cx| {
                c.input
                    .update(cx, |input, cx| input.set_text("/provider", cx));
                c.submit_text("/provider".to_string(), cx);
            });
        });
        visual.run_until_parked();
        view.update_in(&mut *visual, |view, _, cx| {
            view.composer.update(cx, |c, cx| {
                assert!(c.pickers.read(cx).provider_mode_draft, "the draft arms");
                // The user thinks better of it and deletes the directive.
                c.input.update(cx, |input, cx| input.set_text("", cx));
                c.on_input_edited(cx);
                assert!(
                    !c.pickers.read(cx).provider_mode_draft,
                    "deleting the directive disarms the draft"
                );
            });
        });
    }

    /// A rewind's composer refill (ADR-rewind-to-a-message-is-all-or-nothing):
    /// the rewound message's text lands in an empty draft on its own chat,
    /// never over text the user started meanwhile. An inactive chat's refill
    /// waits in that chat's stash rather than touching the visible input.
    #[gpui::test]
    fn a_rewind_refill_fills_only_an_empty_draft_on_the_rewound_chat(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| cx.set_global(crate::theme::Theme::default()));

        struct TestView {
            composer: Entity<Composer>,
        }

        impl Render for TestView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(self.composer.clone())
            }
        }

        let state = cx.new(|_| AppState::new());
        state.update(cx, |s, cx| {
            s.selected_chat = Some("chat-1".into());
            cx.notify();
        });
        let (view, visual) = cx.add_window_view(|_window, cx| {
            let composer = cx.new(|cx| Composer::new(state.clone(), cx));
            TestView { composer }
        });
        visual.run_until_parked();

        // An empty draft takes the rewound text.
        view.update_in(&mut *visual, |view, _, cx| {
            view.composer.update(cx, |c, cx| {
                c.refill_after_rewind("chat-1", "fix the parser", cx);
                assert_eq!(c.input.read(cx).text(), "fix the parser");
                assert!(c.staged_refs().is_empty());
                // A draft the user started meanwhile is never clobbered.
                c.input
                    .update(cx, |input, cx| input.set_text("meanwhile…", cx));
                c.refill_after_rewind("chat-1", "fix the parser", cx);
                assert_eq!(c.input.read(cx).text(), "meanwhile…");
                // Another chat's rewind leaves the visible draft alone and
                // fills only that chat's inactive stash.
                c.refill_after_rewind("chat-other", "other chat's rewind", cx);
                assert_eq!(c.input.read(cx).text(), "meanwhile…");
                assert_eq!(
                    c.drafts.get("chat-other").map(String::as_str),
                    Some("other chat's rewind")
                );
                // An existing inactive draft is just as protected.
                c.refill_after_rewind("chat-other", "replacement", cx);
                assert_eq!(
                    c.drafts.get("chat-other").map(String::as_str),
                    Some("other chat's rewind")
                );

                // Existing inactive chips also veto the whole refill, so a
                // body cannot be paired with a different message's stage.
                c.path_refs.insert(
                    "chat-chips".into(),
                    vec![crate::path_refs::PathRef {
                        id: "existing".into(),
                        path: "/tmp/existing.txt".into(),
                        is_dir: false,
                        managed: false,
                    }],
                );
                c.refill_after_rewind("chat-chips", "must not replace the chips", cx);
                assert!(!c.drafts.contains_key("chat-chips"));
                assert_eq!(c.path_refs["chat-chips"][0].id, "existing");
                // Prepare an empty destination for the navigation case below.
                c.input.update(cx, |input, cx| input.set_text("", cx));
                c.drafts.remove("chat-other");
            });
        });

        state.update(&mut *visual, |state, cx| {
            state.select_chat(Some("chat-other".into()), cx)
        });
        visual.run_until_parked();
        let managed = crate::path_refs::PathRef {
            id: "late".into(),
            path: format!("/tmp/{}.png", uuid::Uuid::new_v4()).into(),
            is_dir: false,
            managed: true,
        };
        let late = crate::path_refs::append_references("late rewind", &[managed]);
        view.update_in(&mut *visual, |view, _, cx| {
            view.composer.update(cx, |c, cx| {
                assert_eq!(c.current_key, "chat-other");
                c.refill_after_rewind("chat-1", &late, cx);
                assert_eq!(c.input.read(cx).text(), "");
                assert!(c.staged_refs().is_empty());
                assert_eq!(
                    c.drafts.get("chat-1").map(String::as_str),
                    Some("late rewind")
                );
                assert_eq!(c.path_refs["chat-1"].len(), 1);
                assert!(c.path_refs["chat-1"][0].managed);
            });
        });

        // Returning to the rewound chat swaps both parts of its stash into
        // the visible composer.
        state.update(&mut *visual, |state, cx| {
            state.select_chat(Some("chat-1".into()), cx)
        });
        visual.run_until_parked();
        view.update_in(&mut *visual, |view, _, cx| {
            view.composer.update(cx, |c, cx| {
                assert_eq!(c.current_key, "chat-1");
                assert_eq!(c.input.read(cx).text(), "late rewind");
                assert_eq!(c.staged_refs().len(), 1);
            });
        });
    }

    /// Both trailer generations restore losslessly: Referenced paths keeps
    /// directories and escapes and round-trips through the real appender;
    /// legacy Attached images restore to the same chip representation. A uuid
    /// stem marks an engine-managed image, a plain name a picker-bound file.
    #[gpui::test]
    fn a_rewind_refill_returns_both_trailers_as_staged_chips(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| cx.set_global(crate::theme::Theme::default()));

        struct TestView {
            composer: Entity<Composer>,
        }

        impl Render for TestView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(self.composer.clone())
            }
        }

        let (view, visual) = cx.add_window_view(|_window, cx| {
            let state = cx.new(|_| AppState::new());
            state.update(cx, |s, cx| {
                s.selected_chat = Some("chat-1".into());
                cx.notify();
            });
            let composer = cx.new(|cx| Composer::new(state, cx));
            TestView { composer }
        });
        visual.run_until_parked();

        let uuid = uuid::Uuid::new_v4().to_string();
        let escaped = "/tmp/say \"hi\"\\slash\nline.rs";
        let original_refs = vec![
            crate::path_refs::PathRef {
                id: "managed".into(),
                path: format!("/tmp/{uuid}.png").into(),
                is_dir: false,
                managed: true,
            },
            crate::path_refs::PathRef {
                id: "directory".into(),
                path: "/tmp/a dir".into(),
                is_dir: true,
                managed: false,
            },
            crate::path_refs::PathRef {
                id: "escaped".into(),
                path: escaped.into(),
                is_dir: false,
                managed: false,
            },
        ];
        // Build the transport with the production appender, not a test-owned
        // imitation of its trailer grammar.
        let raw = crate::path_refs::append_references("look at these", &original_refs);
        view.update_in(&mut *visual, |view, _, cx| {
            view.composer.update(cx, |c, cx| {
                c.refill_after_rewind("chat-1", &raw, cx);
                assert_eq!(c.input.read(cx).text(), "look at these");
                let refs = c.staged_refs();
                assert_eq!(refs.len(), 3, "the trailer returns as chips: {refs:?}");
                assert!(refs[0].managed, "a uuid stem is an engine-managed image");
                assert!(refs[1].is_dir);
                assert_eq!(refs[1].full_path(), "/tmp/a dir/");
                assert!(!refs[1].managed);
                assert_eq!(refs[2].path.to_string_lossy(), escaped);
                assert_eq!(
                    crate::path_refs::append_references(c.input.read(cx).text(), refs),
                    raw,
                    "a resend preserves the body, directory, escapes, and managed image"
                );

                // The older unquoted image trailer remains readable. Clear
                // the draft first: a refill must never merge two stages.
                c.input.update(cx, |input, cx| input.set_text("", cx));
                c.path_refs.remove("chat-1");
                let legacy = format!(
                    "legacy body\n\nAttached images (local files, referenced below):\n- /tmp/{uuid}.png\n- /tmp/notes.txt"
                );
                c.refill_after_rewind("chat-1", &legacy, cx);
                assert_eq!(c.input.read(cx).text(), "legacy body");
                let refs = c.staged_refs();
                assert_eq!(refs.len(), 2, "legacy trailer returns as chips: {refs:?}");
                let image = refs
                    .iter()
                    .find(|r| r.path.extension().is_some_and(|e| e == "png"))
                    .unwrap();
                assert!(image.managed);
                let text = refs.iter().find(|r| r.path.ends_with("notes.txt")).unwrap();
                assert!(!text.managed, "a picker-bound file is not managed");
            });
        });
    }
}
