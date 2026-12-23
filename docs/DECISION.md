# Decision log

Every load-bearing decision, one entry each: the decision, the alternatives
rejected, and the commit(s) that landed it. `git show <sha>` restores the
full context. Current behavior lives in the [subsystem pages](subsystems/README.md);
this file only answers *why* — never *how it works today*.

Anchors are the entry slugs: `ADR-<slug>` citations in code and docs
resolve by searching this file. Supersession is an inline line on the old
entry; a changed decision appends a new entry, never edits an old one.

A decision earns an entry only if it names a rejected alternative, spans
modules or a serialized format, or someone might plausibly relitigate it.
Everything else belongs in a code comment.

## Index

Entries by the subsystem page they constrain. Read the row for your
area before changing code; a new entry adds its slug to its page's row
in the same commit.

| Page | Entries |
| --- | --- |
| [run-loop](subsystems/run-loop.md) | [turn-completion-is-an-engine-owned-event](#turn-completion-is-an-engine-owned-event) · [agent-core-is-a-holt-owned-workspace-crate](#agent-core-is-a-holt-owned-workspace-crate) · [foreign-thinking-is-dropped-not-replayed-as-text](#foreign-thinking-is-dropped-not-replayed-as-text) · [turns-resume-from-an-intent-journal](#turns-resume-from-an-intent-journal) · [context-report-captures-the-main-request](#context-report-captures-the-main-request) · [context-report-falls-back-to-a-next-request-preview](#context-report-falls-back-to-a-next-request-preview) · [context-preview-loads-mcp-independently](#context-preview-loads-mcp-independently) · [context-report-counts-mcp-tools-by-loading-state](#context-report-counts-mcp-tools-by-loading-state) · [context-preview-targets-the-queue-head](#context-preview-targets-the-queue-head) · [mcp-connections-are-per-server-single-flight](#mcp-connections-are-per-server-single-flight) · [retry-now-wakes-only-the-current-backoff](#retry-now-wakes-only-the-current-backoff) · [retry-now-names-the-backoff-it-answers](#retry-now-names-the-backoff-it-answers) · [workflow-tool-requires-explicit-slash-invocation](#workflow-tool-requires-explicit-slash-invocation) |
| [persistence](subsystems/persistence.md) | [history-is-a-separate-persisted-record](#history-is-a-separate-persisted-record) · [transcript-append-only-log-per-chat-lock](#transcript-append-only-log-per-chat-lock) · [turns-resume-from-an-intent-journal](#turns-resume-from-an-intent-journal) · [step-checkpoints-in-a-chat-owned-object-store](#step-checkpoints-in-a-chat-owned-object-store) · [a-tests-verdict-is-earned](#a-tests-verdict-is-earned) |
| [toolset-mechanics](subsystems/toolset-mechanics.md) | [in-process-ripgrep-for-content-search](#in-process-ripgrep-for-content-search) · [web-tools-full-text-ungated-pluggable-search](#web-tools-full-text-ungated-pluggable-search) · [agents-read-chats-through-validated-chat-links](#agents-read-chats-through-validated-chat-links) · [mcp-servers-join-as-engine-clients-behind-the-gate](#mcp-servers-join-as-engine-clients-behind-the-gate) · [mcp-tool-schemas-defer-through-a-loader](#mcp-tool-schemas-defer-through-a-loader) · [todo-card-is-the-record](#todo-card-is-the-record) · [chat-controls-consolidate-created-chat-live-state](#chat-controls-consolidate-created-chat-live-state) · [model-facing-time-is-pulled-not-embedded](#model-facing-time-is-pulled-not-embedded) · [agent-commands-run-under-git-bash-on-windows](#agent-commands-run-under-git-bash-on-windows) · [addressed-path-vocabulary](#addressed-path-vocabulary) · [mcp-presets-are-a-compiled-catalog](#mcp-presets-are-a-compiled-catalog) · [mcp-presets-use-a-separate-private-store](#mcp-presets-use-a-separate-private-store) · [preset-installations-commit-only-after-a-successful-probe](#preset-installations-commit-only-after-a-successful-probe) · [mcp-presets-authorize-through-public-client-flows](#mcp-presets-authorize-through-public-client-flows) · [playwright-preset-pins-its-package-and-installs-nothing](#playwright-preset-pins-its-package-and-installs-nothing) · [mcp-grants-follow-the-mounted-installation](#mcp-grants-follow-the-mounted-installation) · [mcp-presets-allow-origin-scoped-oauth-endpoints](#mcp-presets-allow-origin-scoped-oauth-endpoints) · [mcp-presets-without-a-key-fallback](#mcp-presets-without-a-key-fallback) · [mcp-presets-read-only-toggles-through-a-probe](#mcp-presets-read-only-toggles-through-a-probe) |
| [provider-transport](subsystems/provider-transport.md) | [three-layer-provider-catalog](#three-layer-provider-catalog) · [custom-providers-accept-plaintext-http](#custom-providers-accept-plaintext-http) · [fetched-models-carry-the-dialogs-reasoning-flag](#fetched-models-carry-the-dialogs-reasoning-flag) · [compiled-model-catalog-refreshes-from-models-dev](#compiled-model-catalog-refreshes-from-models-dev) · [retired-models-leave-the-compiled-catalog](#retired-models-leave-the-compiled-catalog) · [provider-overlay-carries-overrides-not-a-snapshot](#provider-overlay-carries-overrides-not-a-snapshot) · [released-boot-snapshots-are-pinned-by-content](#released-boot-snapshots-are-pinned-by-content) · [fetched-models-adopt-the-catalogs-record](#fetched-models-adopt-the-catalogs-record) · [provider-definition-and-key-land-as-one-operation](#provider-definition-and-key-land-as-one-operation) |
| [subagents](subsystems/subagents.md) | [subagents-use-independent-history-and-foreground-results](#subagents-use-independent-history-and-foreground-results) · [agent-fan-out-is-one-call-with-display-only-item-parts](#agent-fan-out-is-one-call-with-display-only-item-parts) · [subagent-spend-is-visible-not-bounded](#subagent-spend-is-visible-not-bounded) · [workflows-run-scripts-in-the-background-and-report-by-continuation](#workflows-run-scripts-in-the-background-and-report-by-continuation) · [workflow-runs-declare-their-plan-up-front](#workflow-runs-declare-their-plan-up-front) |
| [workflows](subsystems/workflows.md) | [workflow-tool-requires-explicit-slash-invocation](#workflow-tool-requires-explicit-slash-invocation) |
| [task-orchestration](subsystems/task-orchestration.md) | [first-turn-background-is-spliced-at-admission](#first-turn-background-is-spliced-at-admission) · [a-side-chat-is-a-task-with-a-root-source](#a-side-chat-is-a-task-with-a-root-source) · [a-share-carries-only-the-confirmed-payload](#a-share-carries-only-the-confirmed-payload) · [unread-is-a-comparison-of-two-persisted-values](#unread-is-a-comparison-of-two-persisted-values) · [task-verdicts-name-the-task-they-answer](#task-verdicts-name-the-task-they-answer) · [managed-development-opens-on-the-users-own-message](#managed-development-opens-on-the-users-own-message) · [a-task-source-is-the-sources-own-conversation](#a-task-source-is-the-sources-own-conversation) · [a-dependency-wakes-once-and-judges-the-latest-records](#a-dependency-wakes-once-and-judges-the-latest-records) · [dispatch-is-an-ordinary-main-turn-surface](#dispatch-is-an-ordinary-main-turn-surface) · [a-busy-reply-rides-its-own-main-timeline](#a-busy-reply-rides-its-own-main-timeline) · [busy-replies-are-read-only](#busy-replies-are-read-only) · [review-commits-verdict-and-report-together](#review-commits-verdict-and-report-together) · [overall-check-freezes-the-task-set](#overall-check-freezes-the-task-set) |
| [write-coordination](subsystems/write-coordination.md) | [known-writes-share-a-permit-and-commands-take-it-exclusive](#known-writes-share-a-permit-and-commands-take-it-exclusive) · [a-stale-write-is-refused-with-the-diff](#a-stale-write-is-refused-with-the-diff) · [an-undo-refuses-mixed-files-whole](#an-undo-refuses-mixed-files-whole) · [a-tests-verdict-is-earned](#a-tests-verdict-is-earned) |
| [prompts-skills](subsystems/prompts-skills.md) | [skills-referenced-in-place-from-standard-roots](#skills-referenced-in-place-from-standard-roots) · [metadata-only-skill-advertising](#metadata-only-skill-advertising) · [skill-invocation-is-an-inline-mention](#skill-invocation-is-an-inline-mention) · [skill-listing-scales-with-context-window](#skill-listing-scales-with-context-window) · [skill-advertisement-opt-out-is-per-skill-device-setting](#skill-advertisement-opt-out-is-per-skill-device-setting) · [available-tools-block-names-the-mounted-builtins](#available-tools-block-names-the-mounted-builtins) · [workflow-tool-requires-explicit-slash-invocation](#workflow-tool-requires-explicit-slash-invocation) |
| [permission-gate](subsystems/permission-gate.md) | [permission-modes-gate-mutations-no-os-sandbox](#permission-modes-gate-mutations-no-os-sandbox) · [addressed-path-vocabulary](#addressed-path-vocabulary) · [mcp-grants-follow-the-mounted-installation](#mcp-grants-follow-the-mounted-installation) · [known-writes-share-a-permit-and-commands-take-it-exclusive](#known-writes-share-a-permit-and-commands-take-it-exclusive) · [task-verdicts-name-the-task-they-answer](#task-verdicts-name-the-task-they-answer) |
| [modes](subsystems/modes.md) | [plan-mode-is-an-independent-approval-checkpoint](#plan-mode-is-an-independent-approval-checkpoint) · [model-setup-applies-stored-proposals](#model-setup-applies-stored-proposals) · [model-setup-scoped-chat-agent-never-applies](#model-setup-scoped-chat-agent-never-applies) · [api-keys-collected-through-key-requests](#api-keys-collected-through-key-requests) · [provider-mode-is-a-chat-mode](#provider-mode-is-a-chat-mode) · [chat-controls-consolidate-created-chat-live-state](#chat-controls-consolidate-created-chat-live-state) |
| [goals-routines](subsystems/goals-routines.md) | [routines-fire-in-process-and-coalesce-missed-fires](#routines-fire-in-process-and-coalesce-missed-fires) · [agent-schedules-routines-through-a-tool](#agent-schedules-routines-through-a-tool) · [goal-mode-verified-loop-at-turn-settle](#goal-mode-verified-loop-at-turn-settle) · [goal-card-drops-the-steps-checklist](#goal-card-drops-the-steps-checklist) · [goal-state-and-work-share-the-queue-journal](#goal-state-and-work-share-the-queue-journal) · [chat-controls-consolidate-created-chat-live-state](#chat-controls-consolidate-created-chat-live-state) |
| [conversation-policy](subsystems/conversation-policy.md) | [attended-sends-run-through-a-paused-queue](#attended-sends-run-through-a-paused-queue) · [steer-starts-a-new-turn](#steer-starts-a-new-turn) · [last-message-edit-restarts-a-turn](#last-message-edit-restarts-a-turn) · [last-message-edit-is-retired](#last-message-edit-is-retired) · [compaction-is-not-a-turn](#compaction-is-not-a-turn) · [automatic-titles-run-outside-pi-hooks](#automatic-titles-run-outside-pi-hooks) · [ask-user-is-a-question-card](#ask-user-is-a-question-card) · [turns-resume-from-an-intent-journal](#turns-resume-from-an-intent-journal) · [rewind-to-a-step-is-all-or-nothing](#rewind-to-a-step-is-all-or-nothing) · [rewind-to-a-message-is-all-or-nothing](#rewind-to-a-message-is-all-or-nothing) · [rewind-confirmation-is-bound-and-recovery-is-fenced](#rewind-confirmation-is-bound-and-recovery-is-fenced) · [task-verdicts-name-the-task-they-answer](#task-verdicts-name-the-task-they-answer) · [workflow-tool-requires-explicit-slash-invocation](#workflow-tool-requires-explicit-slash-invocation) · [storage-errors-surface-outside-the-queue](#storage-errors-surface-outside-the-queue) |
| [terminals](subsystems/terminals.md) | [terminals-belong-to-chats-and-end-with-the-app](#terminals-belong-to-chats-and-end-with-the-app) · [chatless-terminals-belong-to-the-space-canvas](#chatless-terminals-belong-to-the-space-canvas) |
| [background-processes](subsystems/background-processes.md) | [background-processes-are-chat-owned](#background-processes-are-chat-owned) · [background-exit-notices-ride-the-user-message](#background-exit-notices-ride-the-user-message) · [workflow-runs-ride-the-background-list](#workflow-runs-ride-the-background-list) · [background-processes-carry-a-model-given-name-and-a-read-only-log](#background-processes-carry-a-model-given-name-and-a-read-only-log) · [background-exited-rows-leave-the-list](#background-exited-rows-leave-the-list) |
| [workspace-git](subsystems/workspace-git.md) | [git2-as-the-git-backend](#git2-as-the-git-backend) · [git-hangs-off-spaces-no-repo-registry](#git-hangs-off-spaces-no-repo-registry) · [branch-is-live-working-tree-state](#branch-is-live-working-tree-state) · [ui-driven-git-writes-agent-surface-stays-read-only](#ui-driven-git-writes-agent-surface-stays-read-only) · [turn-diff-net-change-baseline](#turn-diff-net-change-baseline) · [turn-change-sets-and-review](#turn-change-sets-and-review) · [turn-restore-from-change-records](#turn-restore-from-change-records) · [session-worktrees-are-chat-owned-isolation](#session-worktrees-are-chat-owned-isolation) · [session-worktree-branches-use-readable-stable-names](#session-worktree-branches-use-readable-stable-names) · [step-checkpoints-in-a-chat-owned-object-store](#step-checkpoints-in-a-chat-owned-object-store) · [rewind-to-a-step-is-all-or-nothing](#rewind-to-a-step-is-all-or-nothing) · [rewind-to-a-message-is-all-or-nothing](#rewind-to-a-message-is-all-or-nothing) · [step-checkpoints-are-bounded-per-chat](#step-checkpoints-are-bounded-per-chat) · [addressed-path-vocabulary](#addressed-path-vocabulary) · [checkout-diff-carries-head-identity](#checkout-diff-carries-head-identity) · [checkout-diff-watch-gates-on-head-identity-too](#checkout-diff-watch-gates-on-head-identity-too) · [checkout-diff-watch-gates-on-the-summaries-too](#checkout-diff-watch-gates-on-the-summaries-too) · [checkout-diff-watch-retires-an-unreadable-checkout](#checkout-diff-watch-retires-an-unreadable-checkout) · [one-checkout-identity-for-frames-spaces-and-chats](#one-checkout-identity-for-frames-spaces-and-chats) · [checkout-diff-watch-probes-root-presence](#checkout-diff-watch-probes-root-presence) · [checkout-diff-watch-opens-on-one-read](#checkout-diff-watch-opens-on-one-read) · [checkout-diff-watch-takes-its-watch-on-one-directory](#checkout-diff-watch-takes-its-watch-on-one-directory) · [an-undo-refuses-mixed-files-whole](#an-undo-refuses-mixed-files-whole) |
| [workspace-files](subsystems/workspace-files.md) | [file-editing-state-belongs-to-spaces](#file-editing-state-belongs-to-spaces) · [addressed-path-vocabulary](#addressed-path-vocabulary) · [known-writes-share-a-permit-and-commands-take-it-exclusive](#known-writes-share-a-permit-and-commands-take-it-exclusive) |
| [shell-registry](subsystems/shell-registry.md) | [home-space-for-project-less-chats](#home-space-for-project-less-chats) · [self-update-trust-is-per-platform](#self-update-trust-is-per-platform) · [self-update-swaps-the-install-in-place-from-a-release-manifest](#self-update-swaps-the-install-in-place-from-a-release-manifest) · [chat-controls-changes-reuse-one-canonical-working-tree-tab](#chat-controls-changes-reuse-one-canonical-working-tree-tab) · [stream-receiver-drop-cancels-server-side-at-once](#stream-receiver-drop-cancels-server-side-at-once) |
| UI, no page | [gpui-kit-owns-the-gpui-stack](#gpui-kit-owns-the-gpui-stack) · [own-send-holds-in-place-when-there-is-reply-room](#own-send-holds-in-place-when-there-is-reply-room) · [main-transcript-is-top-anchored](#main-transcript-is-top-anchored) · [nested-scroll-containers-isolate-wheel-events](#nested-scroll-containers-isolate-wheel-events) · [urls-wrap-after-slashes-never-before](#urls-wrap-after-slashes-never-before) · [ui-strings-live-in-a-compile-time-catalog](#ui-strings-live-in-a-compile-time-catalog) · [chat-controls-consolidate-created-chat-live-state](#chat-controls-consolidate-created-chat-live-state) · [background-processes-carry-a-model-given-name-and-a-read-only-log](#background-processes-carry-a-model-given-name-and-a-read-only-log) · [background-exited-rows-leave-the-list](#background-exited-rows-leave-the-list) · [main-window-opens-asynchronously](#main-window-opens-asynchronously) · [text-selection-rides-gpui-kits-window-layer](#text-selection-rides-gpui-kits-window-layer) · [selection-participant-is-the-scrolling-surface](#selection-participant-is-the-scrolling-surface) · [official-gpui-through-gpui-kit](#official-gpui-through-gpui-kit) |

---

## git2-as-the-git-backend

`38d0858`. The git slice runs on `git2`. Rejected: `gix` (API churn across a
very large surface) and shelling to system `git` (install dependency,
porcelain-parsing fragility, version drift). The workspace's first C
dependency is deliberate — a crates.io build, not another `third_party`
snapshot. Swapping the backend later re-opens checksum and patch semantics.

## git-hangs-off-spaces-no-repo-registry

`38d0858`. Git serves the folders of spaces; there is no repo registry
(`ListRepos`/`AddRepo`/`CloneRepo`/`CreateRepo` stay unserved by design).
Checkout identity is `sha256(deviceId ‖ NUL ‖ git_dir)`. A parallel registry
would duplicate what spaces already model and re-open identity questions.

## turn-diff-net-change-baseline

`38d0858`. The turn diff is the net working-tree change since the chat's
last Turn started, against a `(HEAD sha, uncommitted patch)` baseline.
Rejected: HEAD-only (misattributes pre-existing dirt to the Turn) and a
full workdir snapshot (juggles `.git/index` while agent tools write
concurrently).

## own-send-holds-in-place-when-there-is-reply-room

`29fbd35`. A send holds the prompt in place when a third of the viewport is
free below; the glide to the top is the fallback. Rejected: the
unconditional pull (motion with no information reads as a flash) and
dropping the anchor (would fork the send path into two streaming
mechanisms). Holding is the degenerate glide.

## in-process-ripgrep-for-content-search

`6132ce3`. Content search runs ripgrep's crates in process. Rejected: a
system `rg` binary (install dependency, version drift — same cause as the
git2 decision) and hand-rolling on `regex` (re-implements
`grep-searcher`).

## main-transcript-is-top-anchored

`6a4e727`. The transcript lays out document-style from the top. Rejected:
keeping Bottom and fixing the load flicker (the flicker was the anchoring
model; Bottom forces a glue-management layer that exists only to fight
gpui's re-glue sentinel) and deleting the spring/glide machinery with the
flip (it is alignment-agnostic and deliberately kept).

## skills-referenced-in-place-from-standard-roots

`8d00fbb`. The filesystem is the skill registry: three standard roots,
nearest-root-wins, rescanned on every use. Rejected: copy-on-import (goes
stale, forfeits the `~/.agents/skills` interop point) and a registration
surface (a convention-based catalog needs no persistence or lifecycle UI) —
the same stance as no-repo-registry.

## metadata-only-skill-advertising

Partially superseded for catalog budgeting by
[skill-listing-scales-with-context-window](#skill-listing-scales-with-context-window).

`8d00fbb`. Skills advertise metadata only; full content arrives by the model
reading `SKILL.md` through the read tool. Rejected: kimi's dedicated skill
tool with host-side injection (adds a tool and a mid-run steer pipeline)
and codex's developer-message placement (no such channel; holt rebuilds
context every run anyway). Manual trigger amended by
`skill-invocation-is-an-inline-mention` (`2a5c7a4`).

## skill-listing-scales-with-context-window

Skill listing uses 2% of the resolved model's context window (approximated as
four characters per token), with an 8000-character fallback when the window
is unknown. Descriptions first clamp to 160 chars, then share the remaining
space round-robin; only the minimal name/location catalog drops trailing
entries. Rejected: a fixed 8 KiB budget for every model, clearing every
description when the clamped catalog overflows, and unlimited metadata.
The progressive-disclosure design stays: full `SKILL.md` bodies still load on
demand, and non-skill prompt sections are unchanged.

## skill-advertisement-opt-out-is-per-skill-device-setting

A skill can be manual-only or disabled: both are omitted from the
`<available_skills>` advertisement block, so neither costs automatic prompt
context. Manual-only stays invocable through `$` mentions and the `/` menu,
which injects its full instructions on use; disabled hides from the menu and
refuses mention submission. The sets are per skill, catalog-unique, and
device-wide. The engine-owned `skill-settings.json` stores both lists, reads
them fresh per prompt build, and normalizes them on save. The UI keeps its
disabled invocation preference in `ui-settings.json` and mirrors it into the
engine record at engine attachment and every settings save, including
installations whose disabled list predates the engine field. Rejected: a
single global advertisement switch (per-skill subsumes it and keeps common
skills advertised), per-chat or per-project scope (no project-level settings
exist, and a scope multiply named would need a third place to look), and a
UI-only key with no engine mirror (the prompt is assembled in the engine — a
record the engine cannot read breaks the UI/engine record boundary).

## branch-is-live-working-tree-state

`ce82eeb`. A branch switch is allowed at any time, including mid-Turn; the
local repo is the single source of truth. Rejected: deferring the switch
while a Turn runs ("a Turn is a Turn"), a pending-intent model
(half-effective states), and mid-session cwd moves. A turn-diff spanning a
mid-Turn switch shows the branch delta — accepted quirk.

## nested-scroll-containers-isolate-wheel-events

`02b825a`. Scrollables nested in a transcript `List` must `.occlude()`; a
bubble-phase wheel handler is insufficient because the outer listener may
run first. The unabsorbed remainder chains to the outer list at the scroll
boundary.

## automatic-titles-run-outside-pi-hooks

`9b20de6`. The title is a one-shot engine-owned background task, not a
pi-core hook (the harness hook registry did not exist). Buys: a separately
configured model, parallel execution, failure without touching the Turn.

## context-report-captures-the-main-request

Partially superseded for the no-snapshot case by
[context-report-falls-back-to-a-next-request-preview](#context-report-falls-back-to-a-next-request-preview).

The detailed Context report captures the main agent loop's converted
`Context` immediately before transport and rides the existing `WatchChatUsage` frame as memory-only data. Rejected: reconstructing
the request from the transcript or persisted History (loses the exact system
prompt, mounted tools, MCP bootstrap, and conversion order), capturing every
engine-owned call (compaction, title, gate review, and subagents would
overwrite the main conversation), and persisting another raw-request record
(duplicates sensitive conversation data and goes stale across restart).
Per-row tokens remain estimates because providers report request-level input,
not an itemized split.

## context-report-falls-back-to-a-next-request-preview

Partially superseded for MCP loading and grouping by
[context-preview-loads-mcp-independently](#context-preview-loads-mcp-independently).

An explicitly opened Context report with no captured request builds a marked
next-request preview through `PreviewChatContext`. The same engine assembly
and History conversion as the real Turn keep its prompt, tools, MCP bootstrap,
and message order aligned. Rejected: leaving old chats empty after restart,
persisting the last raw request, generating previews from the usage watch
(would connect MCP during ordinary startup), and maintaining a UI-only
approximation of prompt/tool assembly. Preview work remains read-only and a
captured main request always wins if it arrives while a preview is building.

## context-preview-loads-mcp-independently

Preview publication has two stages: basic Context first, then independent
MCP server groups after parallel initialization. Reopening an existing
preview does not regenerate it merely because the surface opened. MCP server
and skill groups are presentation-only projections; the complete System
Prompt string and ordered History are preserved. Rejected: blocking all
content on the slowest server, holding the pool lock across network calls,
serial server initialization, rebuilding on every open, and extracting or
rewriting prompt text to manufacture groups.

## context-report-counts-mcp-tools-by-loading-state

This PR. The Context report's MCP tool rows carry a loading state and count by
it. A tool the model's provider keeps out of the static tool list, and that no
real `mcp_tools` call has loaded, is `deferred` and counts only its catalog
line — a line the bootstrap result row gives up, so the catalog is counted
once. Every other MCP tool is `loaded` and counts its full schema, which is
every MCP tool on a provider that does not defer schemas. The state is derived
at snapshot time from the captured Context, using the provider's own
`split_deferred_tools` plus one shared per-API deferral judgement. Rejected:
treating the bootstrap's deferred-only names as loaded (the pair names every
mounted tool, so a new chat would count every schema in full); counting every
tool at its full schema (a deferring provider's report would overstate it);
letting the UI guess from the `mcp__` prefix (the UI does not know whether the
provider defers); and adding a third state for a statically sent schema (the
report needs only the catalog and schema sizes).

## context-preview-targets-the-queue-head

A preview's provider, model, reasoning level, and cwd mirror the request the
queue runs next — the same answer the frame's occupancy denominator already
follows — falling back to the chat's stored selection only while the queue
holds nothing. The stored permission mode answers for any target (a
request's own mode field is vestigial wire compat), and moving the selection
or toggling Plan/Provider mode clears a published preview so the next open
rebuilds. Rejected: previewing the composer's current pick while a queued
item waits on another model or folder (the report would show a model the
next request never uses), and clearing a captured real request on selection
moves (the capture stays the truth about the last request). Known deltas,
accepted: a worktree-pinned queued request previews its fallback cwd, and a
queued background workflow previews the ordinary main prompt — both are
documented on the run-loop page.

## mcp-connections-are-per-server-single-flight

One fresh connect per server at a time, held across the handshake by a
per-server gate the concurrent callers (parallel Turns on different chats,
a preview against a running Turn) line up behind; the loser re-checks the
pool and reuses the winner's connection. Rejected: holding the POOL lock
across network calls (serializes every other server's snapshot, already
rejected once above) and letting concurrent callers each spawn a subprocess
(the old pre-parallel behavior's double-connect race: two processes for one
server, one orphaned at Arc drop, both fighting over the port or lockfile a
server may hold).

## history-is-a-separate-persisted-record

`d972e67`. The model-facing History is its own append-only JSONL, appended
per message. Rejected: rebuilding from the Transcript on load (display
shapes are lossy; remembering something other than what the user sees is
worse than visibly remembering nothing), reusing pi's session codec (a
tree-shaped model holt does not use), and per-Turn writes (a crash mid-Turn
would lose completed tool results). Holt repairs on write because pi's
request-time repair discards aborted assistant messages outright.

## compaction-is-not-a-turn

`d972e67`, amended `9cbfa4e`. Compaction runs before a Turn, between tool
rounds, and after an overflow — never as a Turn. Rejected: turn-start-only
(overflow hits mid tool-loop), `transform_context` (cannot mutate the
loop's context), and modeling compaction as a Turn (would reset turn-scoped
state). In-Turn compact-and-continue was first rejected, then adopted
(`9cbfa4e`): ending the Turn made the user re-trigger what the engine
already knew it owed.

## permission-modes-gate-mutations-no-os-sandbox

`98a75a0`. Mutating calls meet a gatekeeper per the chat's mode; the
predicate is tool identity only. Real OS sandboxing was evaluated (Seatbelt,
Landlock+seccomp) and rejected: it could only confine bash, its
network-blocked profiles break cargo/npm, and it needs a per-OS kernel
story. No read-only tier and no path confinement — every mutating call
meets the gatekeeper regardless of target. A sandbox can slot beneath the
modes later as enforcement.

## steer-starts-a-new-turn

`c8ea119`. Steer interrupts the running Turn, waits for cleanup, and starts
a new Turn — explicit interruption over pi's loop-boundary message
injection, which cannot stop ongoing work and would bypass holt's per-Turn
transcript, repair, and diff semantics.

## subagents-use-independent-history-and-foreground-results

`c282635`. Partially superseded: background execution now exists for
workflow runs (`workflows-run-scripts-in-the-background-and-report-by-continuation`);
`Agent` itself stays foreground.
Children start from a brief, not the parent's History; the final
summary is the tool result. Background execution and follow-up
instructions are out of scope; the parent owns child execution, and there
are no automatic worktrees, merging, or rollback.

## terminals-belong-to-chats-and-end-with-the-app

`dcbe375`. Partially superseded: native Dock quit on macOS now uses GPUI's
non-cancellable exit path and skips the confirmation
(`gpui-kit-owns-the-gpui-stack`); window chrome and Cmd+Q still confirm.
Chat-less ownership is amended by
[chatless-terminals-belong-to-the-space-canvas](#chatless-terminals-belong-to-the-space-canvas).
Terminals belong to chats (not spaces), live only as long as the
app (no background host, no restoration), and any ending close requires
confirmation. Independent of the agent's bash tool.

## chatless-terminals-belong-to-the-space-canvas

Both terminal hosts open on a new-chat canvas under `space-canvas:<space>`;
a real Chat keeps `chatId` ownership. Switching Spaces or returning to the
canvas restores that canvas's live tabs. Rejected: requiring the first message
before a terminal can open, and re-owning a live PTY when its canvas becomes a
Chat — an unnecessary lifecycle migration that breaks the existing restore
semantics. Nothing persists across restart, and close confirmation is
unchanged.

## agents-read-chats-through-validated-chat-links

`0e809d0`. Cross-chat reads go through `read_chat` with validated links,
returning only transcript-visible text — never the model-facing History
(internal tool traffic; results would differ after compaction). Chat
content is untrusted data, not instructions.

## turn-completion-is-an-engine-owned-event

`8a8ecfd`. Turn completion is a typed engine-owned event published only
after durable settlement, live-only — one stable identity for any future
consumer, instead of each consumer inferring completion from session
snapshots.

## file-editing-state-belongs-to-spaces

`b0efe94`. File tabs, unsaved contents, and tree expansion belong to the
Space and are shared by its chats — per-chat drafts would let two chats
edit the same file blind to each other. Sharing the tab presentation does
not transfer ownership of the other views (the terminals decision is the
deliberate contrast).

## ui-driven-git-writes-agent-surface-stays-read-only

`5adc754`. Partially superseded: the UI write trio (stage/unstage/commit)
was removed. What stands: the agent's git surface stays read-only — wiring
git writes into the agent toolset must be an explicit future decision.

## attended-sends-run-through-a-paused-queue

`e15d06a`. The pause after a failure is not absolute: a first acceptance
while the channel is settled runs alone through a one-shot persisted grant
bound to the message id. Before it, one transient failure cost one manual
click per message, indefinitely.

## web-tools-full-text-ungated-pluggable-search

`4e0165b`, amended `95fa5e8`, `3bb8c3a`. Full text, never a model summary
(no hidden second model). Search backends are the user's choice —
provider-locked server-side search rejected (holt is multi-provider).
Neither tool enters the gate: fetch is a read, and the exfiltration channel
it leaves open is answered by domain rules, not per-call approval theater;
no SSRF filter either (localhost is a first-class use; bash already reaches
the network). Amendments: keyless Exa is active before any setup and off
persists (`95fa5e8`); user-defined backends describe the service's own
shape (a request template + JSON Pointers, or one MCP tool) in a separate
keyless file that never fails startup (`3bb8c3a`). Survey: docs/research/web-tools.md (five-way comparison —
Claude Code, Codex, opencode, Kimi, pi).

## turn-change-sets-and-review

`6cf767c`, amended `68c4ab2`. A settled Turn's change set is an immutable
review record: baseline after admission, per-file before/after persisted,
failed and interrupted Turns keep theirs. Amendment: a last-message edit
retracts the pruned Turn's record with it — the replacement Turn reruns
under the same message id from a baseline that already contains the work.

## plan-mode-is-an-independent-approval-checkpoint

`cc2dce5`, amended `cefaabb`, `34196f4`. Planning approval is a checkpoint
orthogonal to the permission mode, enforced by the toolset not the prompt.
v1 (plan documents on disk plus write/submit tools) was dropped when the
design was aligned with Codex's plan mode (`cefaabb`); submission then
became the structured `submit_plan` tool with the text block as fallback
(`34196f4`). The enforced read-only set and approval cards held throughout.

## model-setup-applies-stored-proposals

`81dbb27`. Superseded by `model-setup-scoped-chat-agent-never-applies`, then
`provider-mode-is-a-chat-mode`. What carries over: proposals are stored and
applied by id (never arguments at apply time), the apply forces human
approval no mode exempts, and keys never enter a chat.

## model-setup-scoped-chat-agent-never-applies

`81dbb27`. Superseded by `provider-mode-is-a-chat-mode` (`b521ef8`): the
hidden setup chat read as a chat squeezed into a modal. The scoping
argument carried over — catalog tools mount only where catalog setup runs;
normal chats' catalog-write capability is nil.

## three-layer-provider-catalog

Partially superseded for the overlay's content by
[provider-overlay-carries-overrides-not-a-snapshot](#provider-overlay-carries-overrides-not-a-snapshot).

`81dbb27`. Compiled under the hand-edited overlay under the live layer;
programmatic writes touch only the live layer. Rejected: the tool writing
`provider-store.json` — restart-gated, the first programmatic writer of a
0600 user-owned file, and it worsens the snapshot-freeze problem.

## custom-providers-accept-plaintext-http

A user-defined provider's `baseUrl` may be plaintext `http` to any host,
and the model records filed under it inherit that allowance; the built-in
catalog layer (compiled catalog, `provider-store.json` overlay, and records
under catalog ids) stays https-or-loopback. The definition is an explicit
user choice of endpoint — an intranet gateway is a first-class case — and
the key travels whatever endpoint the definition or a record filed under it
names: both are the provider the user opted into, so the allowance belongs
to the provider, not to one host. Boot drops a definition that shadows a
catalog id or whose map key differs from its inner id, before model records
inherit any allowance; live custom lookups exclude catalog ids as well, so
an inert definition cannot redirect probe or key targets. Rejected:
relaxing the catalog layer too (its ids promise safe defaults, and an
accidental plaintext edit there should fail, not leak), and an
`allowInsecure` flag on definitions (config nobody asked for — picking the
`http` URL *is* the opt-in). The URL-shape rules stay for both layers:
usable http(s) endpoints, never credentials in the URL.

## foreign-thinking-is-dropped-not-replayed-as-text

`b57c49b`. When history is replayed to a different model,
`transform_messages` drops non-redacted foreign thinking blocks instead of
converting them to text. Rejected: pi-core's convert-to-text — observed
2026-10-16 after a mid-chat GLM→Kimi switch, ~120 replayed turns of
reasoning-as-text taught Kimi K3 to emit its own reasoning in the text
channel (0 thinking tokens, the whole reply as reasoning prose, so the UI
showed raw thinking with no fold); reproduced standalone by replaying the
same contaminated history to the kimi endpoint, while a clean history
returns proper thinking blocks. Claude Code likewise never replays foreign
thinking. Same-model thinking still replays, signature intact.

## api-keys-collected-through-key-requests

`6099d5f`, amended `933230a`. Keys arrive through request cards, never as
chat text; the value goes straight to the credential store and entering it
approves the exact destination shown (a changed baseUrl re-arms the
request). Amended by provider-mode: the card lives in the transcript and
approvals persist with the chat.

## last-message-edit-restarts-a-turn

`8308b5f`. Superseded by `last-message-edit-is-retired` (`22d3d4b1`). Only
the latest user message is editable; submission cancels the
active Turn, prunes that message's later transcript and History, preserves
the identity, and reruns with current settings. Existing side effects and
usage are retained — editing changes conversation state, not the working
tree or accounting.

## last-message-edit-is-retired

`22d3d4b1`. `EditLastMessage` and the transcript's inline editor are gone;
rewind is the only path that changes a conversation's history. Editing the
latest message and rerunning its Turn kept workspace side effects, while
rewind restores the working tree together with the conversation — two paths
that disagreed about what "change my last message" means. The composer's
draft refill after an applied rewind already hands the message back for
editing before it is sent again, so nothing is lost. Rejected: keeping both
(the prune-requeue machinery, the Goal opening-Run refusal, and the pen's
hide rule exist only for the edit), and editing in place through rewind
(rewind must confirm file conflicts and refuses while an older plan is
staged, so it cannot be the quiet draft affordance).

## transcript-append-only-log-per-chat-lock

`f8fcced`, amended `671f35c`. The transcript is an append-only JSONL behind
a per-chat lock. Before: a whole-file snapshot on a 120 ms tick — O(session)
per publish, quadratic growth (measured ≈130× on a real session: 85 MB for
a 647 KB entry), and one runtime-wide lock serializing every chat's
persistence. The full entry line stays the replay's self-heal anchor;
streaming landings became incremental `parts`/`part` lines (linear) in
`671f35c`.

## mcp-servers-join-as-engine-clients-behind-the-gate

`306218e`. The engine speaks MCP as a client; every `mcp__` call is presumed
mutating by prefix. Rejected: trusting `readOnlyHint` (the spec calls
annotations untrusted) and never gating (foreign code with zero audit
surface). Lazy lifecycle, no background restart loop; stdio children get a
sanitized environment (a Dock-launched app inherits launchd's PATH, which
cannot resolve `npx` at all). Survey: docs/research/mcp.md.

## skill-invocation-is-an-inline-mention

`2a5c7a4`. Invocation is an inline `$` mention in an ordinary message — one
path means one parser, one error story, one queue semantics; a mention is
part of a message, so staging/editing apply uniformly. The linked form is
path-authoritative and bypasses shadowing. Rejected: keeping the exclusive
`/skill` queue item alongside mentions, and name-only resolution (the path
disambiguates same-name skills).

## provider-mode-is-a-chat-mode

`b521ef8`, amended `06b8a00`. Catalog setup is a chat mode, not a dialog.
Rejected: the dialog (its problems were structural), a form-first flow with
AI autofill (brings back the form the feature exists to avoid), mounting
catalog tools in every chat (prompt-injection surface), and in-memory
proposals (cards in a persisted history would dead-end after a restart).
The staleness gate fingerprints only the touched providers — a
whole-catalog baseline would stale every card on any other write.
Amendment: mode entry/exit moved to `/provider` and `/plan` directives with
a top-right state card (`06b8a00`).

## mcp-tool-schemas-defer-through-a-loader

`d637cd6`. MCP schemas leave static context and load through a loader tool
whose synthetic pair marks the Turn's snapshot through deferred-only names;
the catalog marker cannot itself deliver a schema, while a real loader
result's added names both defer and deliver. Rejected: a per-provider
conditional bootstrap, a static catalog in the system prompt (busts the
cache prefix on every config change), a per-tool deferral flag in
`mcp.json` (user-tunable fragmentation of a harness invariant), and using
one name list for both catalog marking and schema delivery (the bootstrap
then loads every tool on the first request). Survey: docs/research/mcp.md.

## session-worktrees-are-chat-owned-isolation

`1cebfab`. The worktree intent is chat state absorbed at command acceptance
(a crash cannot drop it), materialized at admission, joining as its own
Space. `CreateWorktree`/`DeleteWorktree` stay unserved — lifecycle beyond
creation-on-demand is a later slice.

## home-space-for-project-less-chats

`4068bf0`. There is no workspace-less conversation: an engine-owned Home
space absorbs project-less chats, so `~` is never a cwd again (the project
skill root collided with the personal root there). `/init` is not offered
in Home — bootstrapping an AGENTS.md is a project act.
Amendment: each Home chat now owns a folder —
`<data_dir>/workspace/<chatId>`, minted with the row and re-asserted at
admission — instead of sharing the Home space's `workspace/default`. One
shared scratch folder meant every project-less conversation read (and
could overwrite) the files of the last one; a space-level folder made
that invisible because each chat still had a `cwd`, just the same one.
`workspace/default` stays the Home SPACE's path and the working directory
of chats minted before the amendment, so their files never move.
Rejected: a separate scratch space per project-less chat (a sidebar
section each, and the space count explodes), deleting a chat's folder on
delete (destructive; the shared folder was never reclaimed either).

## ask-user-is-a-question-card

`d6f4c13`. A question is a non-blocking card that stops the Turn; the
answers arrive as the next user message. Rejected: a blocking tool (the
permission vocabulary answers "may I?", not arbitrary content, and an
in-memory block goes stale across restarts). The card state rides the doc,
so it is restart-safe by construction.

## turn-restore-from-change-records

`032c8ac`. Restore writes a record's old content back by plain file I/O —
no Git — gated per file on the disk still hashing to the record. A file
that moved on is refused, never merged.

## agent-schedules-routines-through-a-tool

Main-chat Turns mount `schedule_routine`; the agent supplies a self-contained
prompt and exactly one of `delayMinutes`, `at`, or `cron`, while the current
Chat supplies the model, permission mode, and Space. Relative delays use the
engine clock and persist as UTC instants so DST transitions cannot move
them. Creation is a mutating tool under the ordinary permission gate, and
the structured `ScheduleRoutine` transcript keeps the name, schedule, and
prompt visible to the approver. Agent ids derive from `(chatId, toolCallId)`
and return the first committed Routine on retry; creation holds the same
registry lock as Space deletion so it cannot leave an active Routine behind
a deleted Space. ~~The description embeds the device zone and the Turn-start
local time~~ (superseded by `model-facing-time-is-pulled-not-embedded`:
the embedded minute-level clock re-keyed the provider cache every Turn;
the description now states the static device zone and points at the
`current_time` tool). Rejected: exposing the raw RPC payload (the model would
invent config and do time math), Bash timer scripts (lifetime, visibility,
and recovery), an untyped chip (the approval loses its subject),
unkeyed creation (a crash can duplicate a committed task), and engine-side
zone coercion (a user may legitimately schedule in a foreign zone).

## routines-fire-in-process-and-coalesce-missed-fires

`5d75c7e`. The scheduler is an engine task alive exactly as long as the
process (no daemon — whether holt should grow one stays open). Missed fires
coalesce into one catch-up run; one live run per routine; a blocked run
waits for the human with no gate timeout.

## agent-core-is-a-holt-owned-workspace-crate

`9bda72d`. The agent core is a workspace crate with its history subtrees in
— a core fix and its consumer land in one commit. Upstream pi is no longer
tracked (goldens pin behavior); the crate keeps MIT and stays free of holt
domain concepts; tests link as one binary and never touch paid APIs or the
developer's environment (`PI_TEST_LIVE` opts in — a deliberate deviation
from upstream's skipIf).

## goal-mode-verified-loop-at-turn-settle

The registry storage and implicit Turn association were superseded by [goal-state-and-work-share-the-queue-journal](#goal-state-and-work-share-the-queue-journal).

`bd5e9ae`, amended `179cbca`. The verifier runs inside the settled Turn's
driver iteration, judged from evidence (tool calls, results, the frozen
change set) — never the model's own plans; a bare COMPLETE without evidence
is no verdict. The continuation is an ordinary visible queue item — a
hidden channel was rejected because holt's queue is durable and
user-editable. A `MessagePart` variant was rejected (a Notice row already
expresses it). Verifier usage books immediately: the Turn's batch settles
before the verifier runs. `179cbca` bounds the pass (120 s wall clock — the
HTTP layer has no total timeout and Stop cannot reach the token) and pauses
on an un-enqueueable continuation.

## goal-card-drops-the-steps-checklist

(issue #49). The goal card stopped rendering the verifier's steps as a
checklist, and the Turn's todo list moved into the card as a labeled
section — the standalone capsule stands down in goal mode, so two similar
cards never stack. The verifier is a judge, not a planner: its own prompt
disowns the `[ ]` half ("plans, intentions, and todo lists are not
progress"), and all-checked never implied COMPLETE — the verdict line is
the sole authority, so the checklist form promised a completion contract
that does not exist. The steps survive on the card only as a compact
`done/total verified` indicator. Rejected: keeping both lists sectioned
on one card (two look-alike checklists with different trust levels —
self-reported intent vs verified evidence — was the duplication being
fixed); restyling the todo capsule as a chromeless line (expanding still
produced a second card); merging the two lists into one (conflates intent
with evidence). The steps' per-item text belongs in the transcript as a
per-check verdict row — an engine change filed as a follow-up, since a
CONTINUE pass pushes no transcript row today.

## urls-wrap-after-slashes-never-before

`d781c50` (issue #44). Superseded by `gpui-kit-owns-the-gpui-stack`: the
patched fork is gone, and gpui-kit's GPUI (`gpui-pre`) takes every wrap and
truncation break candidate from `icu_segmenter`'s UAX #14 line segmenter,
which already breaks after `/` and never before it — the behavior below
holds without a Holt patch.
The vendored gpui wrap rule breaks
after `/` and never before it, in all three copies of the candidate rule
(`LineWrapper::wrap_line`, `LineLayout::compute_wrap_boundaries`, and
`truncate_wrapped_line`) and in their no-candidate hard-break fallbacks:
inside a URL the only `/` preceded by a non-word char is the `://` pair,
so the old rule made the scheme the URL's single break point and greedy
wrapping always split it (`https:/` + `/open…`) — and the fallback could
land on the second `/` just the same. Rejected: holt-side softening of
the chip error text (ZWSP break hints pollute copied text, and every
other wrapped surface — markdown prose, `line_clamp` state cards — kept
the bug), and making `://` unbreakable alone (a URL then has no break
candidate before its first path slash and hard-breaks mid-hostname).
Matches browser behavior: break after the solidus, never before it.

## todo-card-is-the-record

`2dc0ce8` and `487b6a2` (issue #47). The `todo` tool is stateless —
every call carries the whole list — and the Turn's one `TodoCard` part,
upserted in place from the result details, is the record (restart-safe by
riding the transcript, like the question card). Rejected: engine-held
chat-scoped state (a second store to persist and reconcile, when the card
already is it); reviving the vestigial ACP `ToolCall::Todo` chip as the
checklist surface (a chip renders one line per call — a card that rewrites
in place is a part, not a chip; the chip stays as the per-call record);
mounting beyond main-chat Turns (the MCP policy — subagent, planning, and
Provider Mode Turns keep their curated toolsets).

## turns-resume-from-an-intent-journal

`52eb35d`, `45231e3`, `2fd3425`, amended `b5993ee` and `e73b1ce`. A Turn cut
off by a crash or quit resumes at launch from its last committed step instead
of being recovered as interrupted; continuing no longer needs a new queue
item. The journal is a new kind in the History JSONL (see
history-is-a-separate-persisted-record): once the permission gate lets a call
through, the engine fsyncs a tool intent before the call runs. On load, a call
without a result is answered by what the journal proves — no intent: not
executed; intent: started and may have partly run, check before repeating (the
old "interrupted by the user … not executed" was wrong for a crash). Nothing
is re-run automatically; the model decides. An unfinished model stream is
never continued: the request is re-sent from History. A Turn that crashes
three times in a row stops resuming and is recovered as interrupted, as is one
the user stopped: Stop, Steer and edit-last record the stop on the started
item before cancelling, so a quit that beats the settle cannot undo it. Core
is unchanged: the engine already owns the last hook before execution (the
gate), and resumption goes through `run_agent_loop_continue`. A hard kill runs
no destructor, so a bash process group outlives it and keeps changing the
workspace; launch kills every recorded group before any Turn resumes.
Resumption is independent of goal mode: goal is one consumer, not the
orchestration of long runs.
Rejected: asking before resuming on open (Stop is how a user ends a run; a
quit is not a decision about the Turn); pi-durable's model of one SQLite
transaction per step over task state machines (a second store beside History,
transcript and queue; Holt no longer builds on pi — its spec and source
informed the intent rule only); automatic re-run of read-only tools after a
crash (a per-tool replay policy saves one model round; deferred until that
round matters); adopting core's ported pi harness scaffold (`agent/harness`,
never wired, every operation `HarnessNotImplemented`, and its session codec
was already rejected); deterministic re-execution against a journal in the
Temporal/Restate style (an in-process loop with one model call per step gains
nothing from replaying code, and model and tool calls cannot be made
deterministic); resuming a half-received provider stream (no provider supports
it). Workspace snapshots per step are deferred to their own entry — they
reopen turn-diff-net-change-baseline.

## step-checkpoints-in-a-chat-owned-object-store

`f3d4a58`, `b69fbaa`. Each tool call that changes files in a Git working tree
records a step checkpoint: every changed path's exact before and after bytes,
as blobs in a bare Git object store owned by the chat
(`checkpoints/<chatId>/objects`), listed in an append-only step log beside it.
The store holds only what the agent's own calls changed: write and edit read
their target around the call; bash stores every uncommitted file's bytes
before the command (identical content is stored once) and takes clean files
from HEAD, so a step's before side is exact bytes — never content rebuilt from
patch text, which loses CRLF and a missing final newline. Files above 10 MiB,
and anything but a regular file, are recorded by path only. A non-Git working
tree records nothing, as its Turn change set answers `Unsupported`. Deleting a
chat deletes the directory; libgit2 has no gc, and per-chat stores need none.
Step ids in the log are opaque to every consumer, so the storage can change
behind them. While a call runs, its start (the before sides) waits on disk; a
crash leaves it there, and the next load measures it against the working tree,
records an interrupted step, and adds the changed files to the cut-off call's
"may have partly run" result — the model still decides, nothing is re-run (see
turns-resume-from-an-intent-journal). This does not reopen
turn-diff-net-change-baseline: the Turn diff keeps its baseline; checkpoints
are a separate per-step record.
Rejected: a Holt-specific blob format now (it rebuilds Git's content
addressing and compression before it can improve on them; revisit for chunked
dedup of large binaries, dedup across workspaces, non-Git folders, or
multi-agent branching); objects in the user's `.git` under a private ref
(grows the user's repository); a whole-tree snapshot per step (the `git
add`-everything disk blowups in OpenCode, Codex, Roo and Cline; libgit2 takes
120–660 ms per scan); APFS `clonefile` (cost grows with file count, ignored
trees included: 38 s on a 141 GB tree); borrowing the user's objects through
alternates (nothing unchanged is stored, and a user's history rewrite plus gc
could prune what a checkpoint points at).

## rewind-to-a-step-is-all-or-nothing

`10cfe6d`, `4b5447b`, `399608d`. Superseded by
`rewind-to-a-message-is-all-or-nothing`. What carries over: the
all-or-nothing refusal before any write, the write-down-whole crash
safety, and the idle chat with usage remaining.
A chat rewinds to just after any tool step of
a settled Turn, conversation and files together, in one action
(`RewindToStep`). The History is cut after the results of the assistant
message that made the call — parallel siblings stay, so no call is left
without its result. The files are put back from the step checkpoints (see
step-checkpoints-in-a-chat-owned-object-store): every step recorded after the
kept tail's newest timestamp, by a call the kept History does not hold, is
undone; subagent steps carry the child's call ids, so only the clock places
them. One file that moved on since its last undone step, whose content was
never stored, or that would leave the work tree refuses the whole rewind
before anything is written — the never-merge stance of
turn-restore-from-change-records, applied to the set. A confirmed rewind is
written down whole and synced first, then carried out: files, the step log
dropping the undone steps (a later rewind would otherwise see them as
conflicts), History, transcript, and the cut Turns' change sets, retracted as
an edit-last prune's are. Every part is idempotent, so the chat's next load
finishes a rewind a crash cut off. The chat stays idle afterwards.
Rejected: rewinding only to a user message (a long Turn could not be entered);
separate conversation-only and files-only rewinds (two states that disagree);
restoring what can be and skipping conflicts (a conversation that no longer
describes the files); continuing the run from the step automatically (the user
rewinds to change course, so the next word is theirs).

## rewind-confirmation-is-bound-and-recovery-is-fenced

Extends `rewind-to-a-message-is-all-or-nothing`. A clean plan carries an
opaque `planId`, and planning/confirmation serialize per chat; `ConfirmRewind`
applies only that identity, never whichever plan happens to be staged when an
older dialog's confirm arrives. Its admission hold is independent of the
user's persisted pause, so refusal cannot undo a pause chosen while confirm
waits, and driver execution ownership rather than the admission checkpoint
decides whether a pre-admission Turn must be cancelled. A resumable `started`
record without a live driver refuses before the durable record lands and
continues its ordinary resume instead of being swept or left unrecoverable.

The durable `rewind.json` lands before workflow stops or the queue sweep.
While it exists, ordinary queue mutations stay fenced; load replays the sweep
and then the recorded conversation/files cut, and any unfinished recovery
keeps new Turns out instead of letting a later replay cut newer work.
Workflow ownership comes from the cut Turns' transcript calls, not compacted
History, and a cut call rejects its report even after unregister.
Rejected: a confirm keyed only by `chatId` (two plans can race); restoring an
entry-time pause boolean (pause ownership is not a stack); sweeping before
the durable record (a failed record loses prompts); logging recovery failure
and reopening admission (new work can be cut later); History-only workflow
attribution (compaction orphans a kept Turn's run); cancellation without a
cut tombstone (settle/unregister/delivery races can re-enqueue a report).

## step-checkpoints-are-bounded-per-chat

`b59bc27`. A chat's step checkpoints are bounded where they are used, not only
when the chat is deleted: at each Turn's admission, under the execution lock,
the oldest steps go past 1200 (down to 1000) and, while the store exceeds 1
GiB, the oldest fifth goes at a time. The store is then repacked: the blobs
the remaining steps reference are copied into a new store that replaces the
old one (a crash between the two renames is completed on the next run). A
rewind marks the store for the same repack, since the steps it undid leave
blobs nothing references. The newest dropped step's timestamp is kept, and a
rewind to a point before it is refused — it could not undo everything after
its point. Maintenance waits while a rewind is still to finish.
Rejected: growth until the chat is deleted (a long task's chat is exactly the
one that keeps running); libgit2 garbage collection (it has none); age-based
expiry (an idle chat would lose its checkpoints while nothing happens in it).

## agent-commands-run-under-git-bash-on-windows

`c9cdc69` and `648d4b2` (issue #52's cross-platform work). Agent commands —
the bash tool and every harness
exec the engine mounts — run under Git for Windows' bash when an install
exists, found in the one order core's harness discovery also uses:
`where bash.exe` (WSL's `System32\bash.exe` excepted), the install root
derived from a resolvable `git.exe`, then the standard install
locations. cmd.exe — the shell COMSPEC names — stays the floor, and
terminals keep it: only the agent toolset prefers bash. Rejected:
COMSPEC always (on a stock Git-for-Windows machine the registry PATH
carries `Git\cmd`, never `Git\bin`, so every sh-syntax command died with
cmd's "'printf' is not recognized"); WSL bash for agent commands (it
boots a Linux world win32 argv and cwd do not translate into — core's
harness supports it through a stdin transport the engine's argv model
cannot); flipping `login_shell()` itself (drags the terminal surface,
whose page owns that observable, into a toolset decision).

## addressed-path-vocabulary

`873900d`. Every path that crosses a boundary — tool arguments, RPC replies
(file listings, reads, renames, watch frames, the git status `workdir`),
persisted turn records (a subagent's `resultPath`, change sets), and the
verbs' error text — is the "addressed" spelling: `/` separators, an uppercase
Windows drive, `\\?\` unwrapped, UNC as `//server/share`, `.`/`..` collapsed
lexically and no symlink resolution. A native `Path` exists only inside the
operation that touches the disk. Rejected: keeping each platform's native
spelling and folding at every comparison (tab ↔ tree row ↔ watch frame ↔
grant is four independent string matches, and Windows's `\\?\` prefix defeats
`starts_with` silently — the whole class of bug this branch spent its time
on); persisting the verbatim spelling (records would stop matching a path the
user types or a checkout on another machine); matching grants
case-insensitively (the grant would then cover a differently-cased sibling the
user never approved, so a case-different path re-asks instead). One rule the
spelling keeps: a backslash outside a Windows-shaped root is a filename
character, never a separator. Superseding this re-opens the UI's string
matching and the persisted record spellings together — see
[the Windows survey](research/windows-compatibility.md) §2 and `tools.rs`
(`normalize_absolute`, `addressed_canonical`).

## ui-strings-live-in-a-compile-time-catalog

`feat/i18n` (survey: [docs/research/gpui-i18n.md](research/gpui-i18n.md)).
Interface strings leave the code for a holt-owned catalog —
`crates/ui/locales/<locale>/<group>.yml`, one file per migration group per
language, rust-i18n `_version: 2` YAML — embedded into the binary at compile
time by `rust_i18n::i18n!` at the crate root and read at render sites as
`t!("group.key")`. `en-US` is both the source language and the fallback, so
an unmigrated surface keeps rendering English and a missing key renders as
the key, never a blank or a crash. A key's first segment is the file it
lives in, so twelve groups migrate in parallel on disjoint key spaces with no
shared file. The language is a device-local `UiSettings` key
(`interfaceLanguage: Option<String>`): `None` follows the OS, resolved once
per launch through `sys-locale` and never written back — the `appearance`
policy — and an explicit choice is sticky. A switch is `settings::update` →
`set_locale` → `refresh_windows` → `set_menus`: the locale is a process
global outside gpui's change tracking, no `notify` reaches an imperative
`t!` read, and the native menu bar is a snapshot. In scope: every string the
UI composes for a person, OS notification bodies included. Out: text facing
the model (prompts, parser markers such as `COMMENT_BLOCK_HEADER`), logs,
engine and RPC content, user and workspace content, and identity strings
(actions, element ids, serialized theme ids, the built-in theme names).
Rejected: the Fluent stack (zero GPUI adopters; four-plus crates and a
translation platform for CLDR plurals a ~1,250-key catalog does not need);
gettext (C toolchain, source-string keying); a homegrown catalog (rebuilds
the macro embedding and BCP-47 fallback rust-i18n already ships, which
gpui-component runs in production); waiting for Zed upstream (#7409 unowned
since 2024-02); an engine-owned locale RPC (a device preference belongs in
`ui-settings.json` beside appearance and fonts — new engine surface for
nothing); one `ui.yml` (one file is one merge conflict for every parallel
migration); rust-i18n's v1 per-locale files (the locale comes from the file
*stem*, so `en-US/shell-chrome.yml` would register a locale named
`shell-chrome`); bare `en`/`zh` tags (sub-tag fallback would silently mask a
mistagged entry); and Zed's RFC stance that embedding is a non-starter —
right for a public translation pipeline, inverted for a fixed language set
shipped with the binary, where no runtime asset IO and no partial
translation on disk are the point.

## self-update-trust-is-per-platform

`5a950a6`, `f533149` (issue #61). Windows and Linux
fail closed unless the release carries a `manifest.json` asset mapping
each artifact name to its sha256, and only macOS may install without one —
its DMG path verifies the Developer ID requirement instead, a chain this
decision stacks on and never weakens. Availability is reported from any
non-prerelease build; only applying is gated on a managed install (an
`.app` bundle, a release-marked Windows directory, an AppImage), so a
`cargo run` or hand-copied binary can see an update but cannot take it.
Rejected: trusting the download URL alone for the unsigned archives
(TLS protects the pipe, not the artifact, and there is no signature to
check); skipping digests everywhere to mirror macOS (would keep
Windows/Linux locked out of self-update entirely); and gating the check
loop itself on a managed install (the issue's acceptance asks unmanaged
installs for availability only).

## self-update-swaps-the-install-in-place-from-a-release-manifest

`5a950a6`, `f533149` (issue #61). Cross-platform self-update is one
mechanism: the Release workflow publishes a `manifest.json` asset — the
release's own version plus a sha256 per artifact name — and each
platform's verified download replaces the running install where it lives
(the macOS bundle from its DMG, the Windows exe, the AppImage), reusing
the asset names the site's download page already serves. Which platform
trusts what is `self-update-trust-is-per-platform`. Rejected: Windows
Authenticode signing (no certificate to sign with; the digest path must
not presuppose one); a Linux tarball + `install.sh` + symlink
(a new asset, download-page changes, and a second install location beside
the AppImage the user already has — in-place replacement is enough);
overwriting the running Windows exe in place (a running exe is locked —
renaming it aside is the one move Windows allows, which forces the
two-step swap and the `.old` leftover cleaned at next start); and
trusting GitHub's TLS alone with no digest binding (no integrity
constraint on unsigned assets — the argument recorded in
`self-update-trust-is-per-platform`).

## agent-fan-out-is-one-call-with-display-only-item-parts

`f52da36`. Partially superseded: the Turn token budget was removed by
`subagent-spend-is-visible-not-bounded`.
Wide delegation is the `Agent` tool with `items`: one
model-written call fans a templated brief over N children, so fan-out
width is no longer bounded by the parent's output tokens. The engine
inserts one display-only spawn part per item (`{callId}#item-{n}`)
after the call's own part, and the UI draws those in its place.
Structured results go through a `submit_result` tool whose parameters
are the requested schema, and `result_mode: "file"` keeps results out
of parent History. A Turn's children share an uncached-token budget
checked at admission. Still foreground: the call waits for every child.
Rejected: a separate `AgentBatch` tool (a second spawn genus for the
UI, usage booking, and approval projection to learn); one part
carrying N subagent refs (a doc-format change for every reader, where
display parts already exist as a pattern — child approval copies);
parsing a JSON final message instead of a submit tool (no
validate-and-retry loop); and bringing back a per-Turn child count
(a count bounds neither spend nor runaway cost — tokens do).

## subagent-spend-is-visible-not-bounded

`0d28842`. Subagent token spend has no cap: delegation exists to do
many things at once, and what the parent needs is the final result,
however many children it took. Spend is shown instead — each settled
chip's total and the fan-out row's sum — and the Turn stays stoppable.
Rejected: the 20M uncached-token per-Turn budget
(`agent-fan-out-is-one-call-with-display-only-item-parts`), which no
recorded run came near yet could fail a legitimate wide fan-out; and a
per-Turn child count, for the same reason. Claude Code's workflow
runtime sets no token budget either, only a per-run agent ceiling against
runaway script loops — the guard to add when orchestration moves into a
script, where a loop can spawn without a model round in between.

## workflows-run-scripts-in-the-background-and-report-by-continuation

`9b61f33`, `71237eb`. Orchestration beyond a few `Agent` calls is a
`Workflow` tool: the model writes a JavaScript body run on an embedded
QuickJS (rquickjs), with `agent()` / `parallel()` / `pipeline()` over the
existing child path. The run is background — the call returns at once —
and the script's return value comes back as an engine-queued Turn (the
goal continuation's path) whose entry carries a new additive
`WorkflowResult` part. Finished agents are journaled by content (role,
schema, prompt, occurrence), so `resume` reuses them; runs never resume
on their own after a restart. Rejected: a foreground call blocking the
Turn (the chat would be unusable for the run's length — the user chose
background); a declarative JSON DAG (no loops, conditions, or
result-driven branching); boa (slower, weaker promise integration) and
V8/deno (binary size and build weight); journaling by start order, as
Claude Code's runtime does (`pipeline` starts later stages in completion
order, so a replay reorders them and misses).

## workflow-runs-declare-their-plan-up-front

A `Workflow` call carries a required `plan` — steps with `after` links,
an optional per-round `agents` count, and `loop {to, max}` back to an
upstream step — beside its script. The engine validates it at launch
(unique ids, known references, no cycle, loops upstream only), stores it
in `plan.json` and on the call's chip input, and admits every `agent()`
against it: the call must name a declared `step`, each `after` step needs
a settled agent first, and a loop runs at most `max` rounds. A refusal
ends the run — `parallel()` cannot turn it into a null — so the graph the
user sees from launch is the one the run walks. The script stays JS; the
plan constrains it rather than replacing it. Rejected: drawing the graph
from the agents started so far (nothing to show before the run, and
phase layers fully linked into a wall of edges at 48 verifiers); a
display-only plan the engine does not check (it drifts from what runs);
replacing the script with the plan as a declarative DAG (rejected in
`workflows-run-scripts-in-the-background-and-report-by-continuation` —
filtering and branching on results need code).

## model-facing-time-is-pulled-not-embedded

Tool descriptions and the system prompt sit ahead of the messages in the
provider's serialized prompt, and prefix caches match from the first
token — so a byte that changes between Turns re-keys the cache and
re-bills the entire conversation as fresh input. `72a340a` embedded the
minute-level local time in `schedule_routine`'s description (a correct
fix for the model guessing UTC, in the wrong channel): every Turn
starting in a new minute then re-sent 100k–460k-token histories
uncached, dropping the device's measured cache hit from ~97% to ~89%
over four days (verified over the usage ledgers — turn-boundary requests
with `cacheRead` pinned at one 2,560-token block). Time the model needs
now reaches it through a pull channel: the `current_time` tool answers
from the engine clock at call time, `delayMinutes` resolves relative
delays tool-side, and `schedule_routine`'s description carries only
static facts (the device zone — a guessed zone fires at the wrong hour —
and a pointer to `current_time`). Rejected: a day-granularity timestamp
in the description (one full-prefix bust per chat per day, and the
Turn-frozen date still goes stale across midnight) and putting "now" in
the system prompt (same prefix position, same bust, for every chat).

## background-processes-are-chat-owned

Agent long-running commands run as tracked process groups in an
engine-owned registry keyed by chat, exposed through three dedicated
tools (`spawn_background`, `process_status`, `kill_background_process`),
detached from Turn cancellation, and ended only by the user, the agent,
chat deletion, or app exit. The mainstream survey (Claude Code, Codex
CLI, opencode, Gemini CLI, ZCode, Cursor, Amp, Droid — 82 verified
facts) shaped the semantics: detached-from-turn is the majority
(Codex's interrupt-kills-background is the recorded counterexample),
no caps/timeout/reaping is the majority (Codex's 64 cap the lone
exception), group-kill with a TERM→KILL grace inside 200 ms–3 s is the
convergent shape, and one-shot reads over polling is where the leaders
landed (Claude Code deleted its polling tool; ZCode deprecated theirs).

Rejected: a `run_in_background` parameter on the `bash` tool (the
majority shape — but `bash.rs` is a pi-core port, and the parameter
would drift it upstream while giving spawn the wrong return shape);
reusing the PTY terminal subsystem (conflates user terminals with agent
processes, and the agent reading output back would need new plumbing
anyway); passive discovery of surviving orphans (no spawn-time intent,
no output — the orphan's pipes are already gone); auto-converting a
timed-out foreground command to background (Claude Code/Cursor do this;
it rewrites `bash` semantics rather than teaching the model the explicit
tool); stdin interaction (interactive processes belong in the terminal
panel — a background process is pipes by construction).

Superseded for exit-notice placement by
[background-exit-notices-ride-the-user-message](#background-exit-notices-ride-the-user-message).

## background-processes-carry-a-model-given-name-and-a-read-only-log

本 PR. A background process carries a model-given task name, and its output
is a read-only log in the right pane.

The name is required. An optional name falls back to the command on screen,
which is the display this change removes; a missing name is a tool error and
starts nothing. `name` stays optional on the wire so a frame from an older
engine still parses. The UI and the engine ship together; `Option` keeps that
contract, and is not a fallback display.

The log is its own view, not a terminal tab. A terminal tab assumes a PTY:
write-back, a resize RPC, `CloseTerminal`, search, and splits. The log reuses
the emulator and the grid. The grid, rather than a plain text list, because
output still carries `\r` progress, clears, and ANSI. A bare `\n` is given a
`\r` in the view; the emulator is unchanged. LF/NL mode (`\x1b[20h`) is not
implemented in this alacritty. `TerminalElement` hosts the terminal and the
log with an enum, not a trait.

`busy_ring` is a new indeterminate ring. `progress_ring` needs a fraction and
`gradient_spinner` is three dots. Reduced motion rests as a static dot. The
view keeps 10,000 lines, the same cap as a terminal. The engine's 1 MiB log
can be longer; the header says when the view has capped.

`Exit` is completion. Any earlier close is an interrupt, retried by hand.
Auto-reconnect would keep requesting against a dead engine, and the row's
disappearance closes the tab anyway. Cleanup uses the session recorded on the
tab. `close_right_surface` only clears the session on screen and needs a
window. Reconcile lives in the UI, which already holds every session's rows;
the engine does not emit a separate "gone" event. A `Gap` does not clear the
grid: the text already shown is still valid, and the marker says output
before it was evicted.

Exit notices ride the next main-chat Turn's system prompt, and only
when the queue is non-empty, for the prefix-cache reason
`model-facing-time-is-pulled-not-embedded` records: an uneventful Turn
must not change one byte ahead of the messages.

## session-worktree-branches-use-readable-stable-names

Session worktree paths and ownership stay keyed by chat id, while new Git
branches use `holt/<adjective>-<noun>-<shortHash>`, deterministically derived
from that id so retries and restarts need no extra persisted name. Branches
already named `holt/<chatId>` remain valid and are reused. Rejected: exposing
the full UUID as the user-facing branch (unique but unreadable); deriving an
English task slug from the prompt or automatic title (translation/model
latency, and the title does not exist at admission); and renaming at push or
PR creation (needless local/remote ref and upstream churn). The readable name
is only an identifier; task semantics stay in the chat, commit, and PR titles.

## gpui-kit-owns-the-gpui-stack

Partly superseded by `official-gpui-through-gpui-kit`: since gpui-kit 1.0
the Kit's default backend is official GPUI 0.3.0, so the `gpui-pre` runtime
named below is history; the facade-only shape stands.

Holt consumes GPUI through `gpui-kit` with the component and asset features
disabled, and deletes the vendored GPUI fork. The existing `gpui` crate name
is Holt's alias for the Kit facade, so ordinary views do not need import-only
churn; the small Tokio bridge remains Holt-owned because Kit does not supply
one. Rejected: keeping a patched fork (the maintenance cost this migration
is intended to remove), adopting `gpui-component` at the same time (an
independent UI migration), and porting the custom within-window blur and
edge-fade renderers (visual parity was not worth retaining renderer patches).

The accepted simplifications are explicit: native window background blur
stays, floating cards lose their separate backdrop blur but keep scene-layer
isolation, edge fades are removed, OS notifications become silent on every
platform (gpui-pre's `SystemNotification` carries no sound field, so the
`completionNotificationSound` setting is removed), and native Dock quit
uses GPUI's non-cancellable exit path. Window chrome and
Cmd+Q still pass through the draft/terminal confirmation gate.

## workflow-runs-ride-the-background-list

`1ec9115`. A live workflow run appears in the background-process list and
watch as a `kind: workflow` row: no pid or exit fields (the row leaves
when the run settles — the transcript chip carries the outcome), an
`agents`/`tokens` progress pair, and `processId` set to the run's
`callId`, so the popover's stop routes to `StopWorkflow`, never
`KillBackgroundProcess`. Stopping is a two-click arm on both affordances
(transcript row, popover), and a stopped run settles a new terminal
`Cancelled` — on the container, its withdrawn agents, and the graph's
unstarted steps (skipped) — rather than `Failed`. Rejected: a separate
`WatchWorkflowRuns` RPC surface (a second popover, watch stream, and
stop affordance for the user to find, when the background list is
already where live engine work is browsed); keeping `Failed` for stopped
runs (the issue #77 report: a withdrawn run read as a failure, its
pending nodes as forever waiting); an undo-style stop (a cancelled run's
in-flight agents cannot be un-sent — confirmation before, not
compensation after).

The merge is surface-only: the agent's own `spawn_background` /
`process_status` / `kill_background_process` tools still see processes
alone, so a run's `callId` never becomes a killable pid on the
model-facing surface.

## fetched-models-carry-the-dialogs-reasoning-flag

Superseded by
[fetched-models-adopt-the-catalogs-record](#fetched-models-adopt-the-catalogs-record):
the fetch dialog has no shared flags any more — levels are each row's — and
the prefill rule below survives there only as a new row's last resort.

`37bda2e`, `9ba9859`. A model added from a vendor listing takes its
Reasoning and Image input flags from the fetch dialog — one shared flag
row over the batch, the manual record form's own fields — and Reasoning
prefills on only when every catalog model the provider offers exposes a
reasoning ladder and none is hidden: a row the listing leaves out cannot
be checked. A mixed catalog or a provider with no catalog rows leaves it
unticked, and user-owned rows never count either way. The rule reads
Holt's catalog, not the vendor's listing — a gateway whose cataloged
models all reason pre-ticks as well; the tick is on screen before
anything is saved, and one click undoes it. The listing is where Holt
meets a model it holds no metadata for, and the vendor's
`GET {baseUrl}/models` answer is not one it can lean on. Rejected:
writing every fetched record `reasoning: false` with no control (what
shipped — the model listed without a ladder, so the chat could never
pick a reasoning level for it); defaulting the flag on (a record so
marked picks a level by default and puts a thinking control on the wire
that a model without reasoning rejects, while an unticked one only
hides the picker); inferring the flag from the id or from a same-id
entry elsewhere in the catalog (a guess about a model the vendor may
serve differently); reading a capability out of the listing (only some
vendors publish one); per-row toggles (a third column for the rare
mixed listing, which two fetch passes already cover — the dialog drops
the ids the provider offers); counting user-owned rows toward the
prefill (the user's own calls are not evidence about the vendor, and
one bad earlier batch would switch the prefill off for good); judging
the listed catalog rows alone (hiding the one ladder-less model of a
mixed catalog would pre-tick the next fetch).

## rewind-to-a-message-is-all-or-nothing

Supersedes `rewind-to-a-step-is-all-or-nothing`, including its rejection of
a message target. A chat rewinds to just before one of its own user
messages (`RewindToMessage` plans, `ConfirmRewind` applies): that message,
its Turn, and everything after leave the conversation together, and every
file those Turns changed goes back to its bytes before the first of them,
from the step checkpoints. The cut message's text returns to the composer
as a refill of an empty draft — body in the input, attachment-ref trailers
back as staged chips (a uuid stem marks an engine-managed image), so a
resent round-trips exactly — and the next word is the user's, edited.
The plan is read-only: a Turn still running keeps running while the dialog
is open, and canceling the dialog leaves the chat untouched. The reply
sizes both the cut and the confirm's side effects for the dialog — the
Turns it removes, the recorded steps it undoes, whether the confirm will
stop a running Turn, how many queued items it deletes, the workflows it
stops by name, and how many plain background processes stay running (they
carry no Turn attribution; the dialog says so instead of stopping them).
The confirm interrupts the running Turn (the Stop command's own motion)
and waits out its settle, then re-derives the plan against post-stop
state so nothing the interrupted Turn wrote escapes the undo — and
nothing destructive happens before that re-derivation validates: a
refusal or a new conflict changes nothing but the interrupt's park on
the queue (lifted again, unless the user had paused it themselves; a
Turn that never settles refuses the same way), while the queued prompts
and the cut Turns' workflows die only with the apply, never with a
refusal. The apply stops the workflow runs the cut Turns launched
(their handle is a call the kept History no longer holds — a
continuation would report into a conversation that no longer contains
its Turn), sweeps every queued item (prompts pointing at the removed
conversation die with it, and the pause self-clears as the last delete
does), and carries out the fresh plan, anchored on the message the user
confirmed. At plan time, while a Turn runs, the conflict verdict is
provisional — the run's own in-flight writes read as Changed against
the checkpoints — so the plan clears conflicts and leaves the verdict to
the confirm's re-derivation instead of dead-ending the dialog on a race
the stop resolves. A message a preparation failure left in the
transcript without a History entry cuts like any other: the History
keeps its prefix and the cut lands at the next boundary; only a
compaction's summary stamped after the target refuses, with its own
reason — keeping a summary that has absorbed what the cut would delete
is worse than refusing. A failed plan clears any earlier staged one: an
abandoned plan must not survive a later confirm. The staged
record carries the whole derivation (the cut Turns, the writes, the
undone steps) into `rewind.json` before any of it happens, so a crash
part-way is finished by the next load without re-deriving from a
conversation the rewind may already have cut — the step cut never needed
this because its anchor survived it, while a message cut removes its own
anchor. A record the retired step-cut build wrote (`toolCallId`, no
`createdAt`/`cutTurns`) is finished by the same load under that build's
own cut derivation; a record no build can parse is warned about and kept,
never silently dropped. Undone steps are the cut Turns' own (subagent
steps carry the parent Turn's message id), plus clock-orphaned steps
after the boundary that no kept History holds. When steps exist but the
work tree can no longer be discovered, the plan refuses with the
change-set surface's stable non-Git phrase rather than git2's raw
message.
Rejected: keeping the step target (its cut point is a place the model
thinks in, not the user; the message is where the user remembers being,
and the refilled draft makes re-entry cheap — the mid-Turn file
granularity the step target kept is the acknowledged loss); a `dryRun`
parameter on one method (two explicit methods, the house style of
`ResolveApproval`); the client confirming by re-sending the plan or the
target (the engine re-derives anchored on the staged message either way);
stopping the Turn at plan time (a hover click and its cancelable dialog
must carry no destructive side effect — the settle-wait belongs to the
confirm); applying only a byte-identical re-derivation (the interrupted
Turn's own steps always move the plan — the drift refusal would make
every stop-then-rewind a two-click retry); persisting the staged-
unconfirmed plan (a restart would apply a stale plan to a chat that moved
on); keeping the queued items through the cut (their prompts answer a
conversation that no longer exists — stale context, and a pause with
nothing left to protect) — and sweeping them before the re-derivation
validates (a refused confirm must not eat the queue: the sweep dies with
the apply); stopping plain background processes with the
workflows (they carry no Turn attribution, so "launched by a cut Turn" is
not answerable — a wrong guess kills a user's process); letting a cut
Turn's workflow run on and report into the cut conversation (the report
lands as a Turn answering a message the conversation no longer holds);
refilling the draft as raw text with the trailer inline (the chips are
the composer's own shape — a uuid stem marks what the engine may
reclaim); and rebuilding a compacted target from the raw History JSONL
(possible, but a first version has no business re-materializing a prefix
the replay rule deliberately dropped).

## compiled-model-catalog-refreshes-from-models-dev

Partially superseded for removal by
[retired-models-leave-the-compiled-catalog](#retired-models-leave-the-compiled-catalog).

The compiled catalog (`crates/core/src/ai/data/models.generated.json`) is
refreshed from models.dev by `scripts/update-model-catalog.py`, run by hand
and committed: the pi generator behind the embedded snapshot was never
ported, and the snapshot (2026-09-05, 1,353 models, 509 reasoning models
without a ladder) had not moved since the merge. The source owns the facts
— `reasoning`, the ladder while it names effort levels, windows, modalities,
prices, names, and tiered prices: a long context costs more and the source
says by how much (`tiers`, each over a context size, or `context_over_200k`
where a row predates them) — and the catalog keeps what the source does not
know: the transport shape (`api`, `baseUrl`, `compat`, `headers`), a level
mapped to another value (`minimal` → `low` on Copilot Claude), the `off`
entry, any non-zero price the source zeroes unless the id explicitly names
a free variant (a subscription is not a measured zero; the usage display
reads the catalog's reference price), and tiers a row already holds — kept
by hand, or read off a source row that no longer names them. Explicitly
free variants keep the source's zero price and drop paid tiers. A new model inherits its
transport from the same-prefix model it most resembles, or from the family
under a version bump in that prefix (`k3.1-pro` after `k3`); a prefix the
catalog splits across transports is skipped and noted, never guessed,
because a wrong transport is a model that cannot be repaired from the UI.
Models missing from the source are not removed — models.dev is incomplete about
regional and plan-specific variants, and hiding is the user's call — but an
entry marked realtime is removed because no compiled chat transport can serve
it: by its own provider's row, or by any provider's when its own no longer
lists it. Providers match by baseUrl first (Holt's `zai` is the coding
endpoint, models.dev's the general one) and id second. Rejected:
fetching models.dev at runtime on Fetch models
(a 6.8 MB third-party request on every user's machine, no transport shape to
show for it, and it does nothing for the compiled catalog users never open
that dialog for — a lookup for user-defined providers stays a separate
decision); porting pi's generator (its per-model gateway routing lives
nowhere but the snapshot, so the script reads the routing back out of the
snapshot instead); hand-editing the JSON (the port's own instruction —
three months of nothing moved).

## retired-models-leave-the-compiled-catalog

A catalog entry leaves when the source retires it: a row its own
provider's listing marks deprecated, a model that listing no longer
carries where it is the provider's own catalog (the generator's
RETIRE_UNLISTED — OpenAI, Anthropic, Google, Mistral, Moonshot and the
hosting vendors; not OpenRouter, Bedrock, Azure, Copilot or a plan, where
models.dev is incomplete about regional and plan-specific variants — a
plan's listing lags, marking deprecated on one plan what it merely omits
on another), or, for a model its own listing no longer carries, an id any
provider marks realtime. A moving alias the source tracks under
another provider's row (`gemini-flash-latest` on Vertex) stays. Rejected:
keeping everything the source dropped for the user to hide (the 2026-11
refresh would have shipped GPT-4 and 4o beside GPT-6, and nothing in the
pickers pushes a retired model out of the way); flagging deprecated
entries and hiding them behind a picker toggle (a new field on the model
record, an RPC row and UI for a state the source has already settled).
The cost is accepted: a chat configured on a retired model stops
resolving after the upgrade and asks for a model again, and a test that
used a retired entry moves to a current model of the same provider, or
builds one from it with the property under test overridden.

## provider-overlay-carries-overrides-not-a-snapshot

Partially superseded for the files an upgrade replaces by
[released-boot-snapshots-are-pinned-by-content](#released-boot-snapshots-are-pinned-by-content).

Partially supersedes `three-layer-provider-catalog`: the overlay's content,
not its layering. Boot used to write the whole compiled catalog into
`provider-store.json` as a hand-editable starting point, and from then on
that copy stood in front of the catalog — a model the catalog retired
stayed listed, a fact it refreshed never landed — so the 2026-11 models.dev
refresh reached no install that had booted once (found by the user's eye on
the OpenAI picker, GPT-4 beside GPT-6). Boot now writes an empty template:
everything in the file is the user's, and the compiled catalog is the
baseline. A parsed file exactly matching the snapshot this build would have
written has no overrides: the next boot keeps it as
`provider-store.json.bak` and replaces it with the template. An older or
different file cannot be proven untouched — timestamps cannot prove it — so
it stays and applies as written, with a warning that counts what it still
shadows. Delete or reset it explicitly to finish that migration. An existing
backup is never overwritten; a matching backup is reused when an earlier
attempt failed before the template rename.
Rejected: a three-way merge against the catalog the copy came from (it
would have to ship every earlier catalog generation to tell an edited
entry from a stale one, for copies that stop existing once they are
migrated); asking in the UI whether to reset the file (a modal for a file
almost nobody edits); keeping the snapshot and refreshing it in place (the
next hand edit would freeze it again).

## released-boot-snapshots-are-pinned-by-content

Partially supersedes
[provider-overlay-carries-overrides-not-a-snapshot](#provider-overlay-carries-overrides-not-a-snapshot):
which files an upgrade replaces. Recognizing only the snapshot this build
would have written left every released copy where it was: each release from
v0.1.0 to v0.9.0 wrote one on first boot and none equals the next build's,
so the refresh still reached no install that had booted once, and each
needed a hand deletion of a file its user had never opened. An upgrade now
also replaces a file that is exactly a snapshot a release wrote. The table
in `provider_store.rs` pins each distinct snapshot by its catalog
generation and the SHA-256 of its parsed entries with object keys sorted,
so formatting and key order never decide a match. The standard did not
move: content stays the only proof, and a file that differs by one field is
still the user's and stays. The table is closed: no build after v0.9.0
writes a snapshot, and every release from v0.1.0 to v0.9.0 wrote the same
forty provider entries — one catalog generation (2026-09-05), serialized
one way — so it is a single line. That line was derived by building each
distinct release state from its tag with a test that called the old `write`
and hashing what it wrote; all eleven states gave one digest. A copy no
line recognizes, such as one an unreleased build wrote, stays with the
warning. Rejected: timestamps (what the first attempt used — a sync tool or a
a restore resets them, and they never were content); shipping every earlier
catalog to compare against (about a megabyte per shape, to carry a fact a
64-character digest holds); leaving released copies in place with a warning
(it lands in a log the user never reads, and the manual step is what the
overlay entry set out to remove).

## fetched-models-adopt-the-catalogs-record

Partially supersedes
[fetched-models-carry-the-dialogs-reasoning-flag](#fetched-models-carry-the-dialogs-reasoning-flag),
which rejected inferring a fetched model's facts "from a same-id entry
elsewhere in the catalog (a guess about a model the vendor may serve
differently)". A company gateway's listing names `gpt-5.4`,
`claude-opus-4-7`, and `glm-5.3` and nothing else; all three are in the
catalog, and the dialog filed each with the shared 200,000 / 8,192, a
blank price, and — once the one Reasoning flag was ticked — the generic
Minimal/Low/Medium/High ladder. That is not "not guessing": the usage ring
divided by a fifth of the real window, Claude was offered a `minimal` it
has no tier for, GLM's `max` was missing, and a paid gateway billed $0. A
wrong default is a guess too, and the worse one.

A listing's id the catalog carries elsewhere now takes the catalog's
record for it — matched on the bare id after the last `/`, so a gateway's
`openai/gpt-5.4` counts. The record is the maker's own listing
(`modelVendors`, which the generator writes: the own-catalog providers minus
the inference hosts, plus the makers' plans under their own family's names —
a plan also serves other makers' models, the Qwen token plans GLM and Kimi
beside Qwen), ahead of a host's copy or a gateway's row: Workers AI serves
GLM-5.3 as `@cf/zai-org/glm-5.3` with a copy's limits, Cloudflare's gateway
row for Claude Opus 4.7 records two of its five levels, and Copilot's adds a
`minimal` it lacks. What carries over depends on the dialect the provider
speaks. A maker's record in the same dialect is taken whole — its ladder's
wire values and `compat` are the model's own protocol, which is what a relay
forwards to. Anything else, and any other dialect, takes the facts (whether
it reasons, which levels it has and lacks, the windows, the modalities, the
list price) in the dialect's default encoding: a gateway's switches say how
to talk to that gateway.

Where the catalog falls short it estimates, and says so. A record that
reasons but names no levels takes the levels of the nearest sibling in its
maker's listings — by version, GLM-5.1 taking GLM-5.2's rather than
GLM-5.3's, a tie broken by name because the index is a hash map. An id the
catalog does not carry starts from the nearest sibling in sight: a row
already on the provider, or one the same listing adopts, matching on the
run before the id's first digit (`glm-4.5`, `GLM-5.1`, and `glm-5` are one
family; `gpt-oss-120b` is not `gpt-5.4`'s) and then the closest version. It
takes that row's numbers and, when the row is the provider's own in this
dialect, the protocol it speaks — a new GLM on `zai-coding-cn` talks like
its siblings — but never its price or its identity. With no sibling, the
plain defaults every blank record used to get, with levels only when every
model the provider lists exposes a ladder: the old dialog's one Reasoning
flag, kept as the last resort and no more than that.

The dialog is a table, one row per listed id — its name over its id,
context window, max output, thinking levels, price, and where the numbers
come from — chosen over the checkbox list after ten rows of it proved
unreadable (user screenshot). An adopted row's numbers read; only its
name is typed over, as every row's is — the name is the row's own, outside
the adoption digest, and a blank one leaves the engine's. An estimate and
a new row show all six levels as switches, amber and dashed where they are
a guess; a new row's numbers are edited in place; when a listing brings
several new rows, one set applies to all of them at once. A row's name
opens as the catalog's, or else the id written the model list's way
(`GLM-5.2 Highspeed`, `Claude Opus 4.7`, `GPT-5.4 (2026-11-01)`) by one
rule in the engine. An id the provider already offers stays in view,
dimmed and unselectable, and `SaveFetchedModels` refuses it: the dialog
used to drop those ids by reading the panel's model list as it opened, so
a click before that list landed offered the provider's own models back,
and Add filed a blank record over the catalog's — a `glm-5.4` with max
output 8,192 over Z.AI's 131,072 (user screenshot).

Levels chosen by hand — an estimate corrected, a new row's switches — make
the row the user's: it is filed whole with no adoption marker, so nothing
regenerates over the choice, and the rest of its facts stay as adopted. An
estimate left alone stays the catalog's and is regenerated with it. The
record form opened on an existing row carries the row whole, ladder and
`compat` in its advanced JSON, so correcting a price no longer files a
ladder-less record over an adopted one. Provider Mode's own proposals are
untouched.

Rejected: keeping the blind defaults (above); the old dialog's shared
numbers and one Reasoning flag (ten identical text boxes and one ladder
for ten models); a name input carrying the bare id (the id twice
over per row, lowercase against the list's `GLM-5.2 Highspeed` — the
engine derives the name the input opens on); hiding the
ids the provider already offers (the user cannot tell why an id is
missing, and a late model list made the drop unreliable — shown dimmed
instead, and the engine refuses the overwrite); levels as a text field (the
six known levels are a closed set); an estimate left unmarked (a guess that
reads as the catalog's word is the blind default again); adopting a dated
snapshot as its alias (`gpt-5.4-2026-11-01` is not `gpt-5.4` — it starts
from it, visibly); asking for the facts per row from scratch (a gateway's
listing is long and the catalog already knows); a reference in place of a
whole record (it stops resolving the day the catalog retires its source);
copying the facts with no digest (the next refresh stands behind a
snapshot again, the thing the overlay entry removed); taking any
same-dialect record whole (a gateway's `compat` is its own protocol).

## background-exit-notices-ride-the-user-message

Exit notices append to the next non-resume main-chat Turn's user message
before that message joins History. The system prompt stays byte-stable, and
resumed and subagent Turns leave the queue untouched. Rejected: the former
system-prompt block, which re-keyed the provider's cached prefix with
transient process output and did not persist the notice with the user
message.

## available-tools-block-names-the-mounted-builtins

The system prompt's tool list is rendered at assembly from the toolset the
Turn actually mounts — one built-in name per line, after every mode, child,
and provider filter — so the prompt cannot drift from what the request
offers. MCP tools and the deferred `mcp_tools` loader stay behind the
template's generic `mcp__` paragraph: their catalog lands after the prompt
is built and can be large, so naming each one would rewrite the cached
prefix and make the preview's prompt change once MCP finishes loading.
Rejected: a hand-maintained list (it drifts, and its replacement shipped as
an unfilled placeholder) and rendering every mounted tool including MCP
servers (prompt bloat and a prefix re-key on every MCP change).
## retry-now-wakes-only-the-current-backoff

Amended for how a click names its backoff by
[retry-now-names-the-backoff-it-answers](#retry-now-names-the-backoff-it-answers):
the weak token alone did not keep a late click from the next retry.

`RetryTurnNow` shortens the wait the retry banner is actually showing, not
the Turn's lifecycle. Each `on_retry` callback arms a fresh token before it
publishes the notice; core races that token against only the current backoff
sleep, while the chat runtime keeps a weak reference and answers false once
the sleep has dropped it. Request-layer and content-free mid-stream retries
share the same rule, and repeated clicks on one live sleep are idempotent.
Rejected: cancelling and re-queueing the Turn (loses in-flight work and
changes queue semantics); a decorative button that waits for the original
deadline; and a chat-scoped persistent wake flag or attempt number (a late
click could skip a later backoff after the advertised one had already ended).
A strong per-chat token was rejected for the same stale-click reason.

## goal-state-and-work-share-the-queue-journal

Chat Controls requires creation, pause/resume, and stop/restart to agree
about which objective each Turn belongs to. `queues/<chatId>.json` now commits
the goal and its work together. The queue's optional goal record supersedes
the registry field at boot and carries a record even after Clear, so a stale
registry copy cannot restore an objective. Each newly started or resumed
objective gets a fresh generation. Generated work persists that identity
through admission, and a verifier can apply a verdict only to its own Active
generation. Pause and Clear journal the stop before signalling cancellation.
In-place objective editing is rejected: Stop followed by a new Composer
`/goal` keeps one atomic creation path.

Considered keeping the goal in `chats.json` and compensating if the queue
write failed. A crash or concurrent admission between the writes could
expose Active without its first Run or admit work for an objective whose
generation had already been retired. One queue journal replacement makes
either complete version recoverable and keeps `WatchChats` as the UI
projection.

## chat-controls-consolidate-created-chat-live-state

Created Chats project active Plan/Provider Mode, the current Goal and the
current Todo list through one Titlebar icon trigger and non-modal Chat
Controls panel. The closed trigger is only an icon between the external-app
opener and terminal toggle: no conversation-column surface, compact live
summary or Goal-blocked badge. The open panel orders Mode, Goal and Todo
without stacking independent cards. Transcript Goal/Todo parts remain the
history, Composer remains the only Goal/Mode-draft input surface, and the panel
calls only the existing Exit/Pause/Resume/confirmed-Stop paths. The open choice
reuses the device-local `goal_card_expanded` setting, while an open right
pane, diff takeover and narrow-layout avoidance are render-only and feed the
same visibility calculation as the trigger's active state. The left sidebar
does not hide them.

Rejected: retaining the independent state card and Todo capsule (two lifecycle
and dismissal models, with stacked or mutually-suppressing surfaces); putting
compact Mode/Goal/Todo summaries or a blocked badge in the closed trigger
(recreates the status-card stack in Titlebar chrome); a modal panel (live
status should not block the conversation); Goal/Todo forms in the panel
(duplicates Composer and the stateless Transcript record); and resetting or
rewriting the open preference on every status/layout update (loses the user's
explicit choice across Chats and restarts).

## checkout-diff-carries-head-identity

Partially superseded for how the watch re-keys by
[checkout-diff-watch-gates-on-head-identity-too](#checkout-diff-watch-gates-on-head-identity-too).

Every `CheckoutDiff` capture now carries two optional identity labels:
`branch` (the checkout's current branch shorthand, `None` when HEAD carries
no branch) and `headSha` (the peeled HEAD commit sha, `None` for an unborn
HEAD — the null-oid stand-in maps to `None`, so `branch: None` +
`headSha: Some` is detached and both `None` is an empty repository). The
Chat Controls' read-only Changes summary renders its branch line and
detached short SHA straight off these fields, on the frames the
`WatchCheckoutDiffs` stream already delivers: the watch covers `.git/HEAD`
at the space root and folds HEAD into the checksum, so a terminal-side
branch switch or detach necessarily re-keys the capture and frames the new
identity — one subscription supplies branch and statistics with a single
freshness model.

Rejected: `Chat.branch` (restamped at every run acceptance, stale between
runs — not the live branch); `ListRefs`' `current` marker (a one-shot RPC
with the picker's own invalidation model, and both detached HEAD and an
empty repository render as "no current row", indistinguishable and SHA-less);
`ConversationSourceContext` (stamped at run acceptance too, and pinned to
the conversation's source, not the live HEAD); `ListGitHistory`'s head sha
(a second one-shot RPC beside the watch — two freshness models for one
label); adding `branch` without `headSha` (cannot show a detached short SHA
nor tell detached from unborn); and a dedicated `GetChatStatus` RPC (a new
engine method surface for one read-only label).

The fields are `#[serde(default)]`, so an old payload decodes with both
absent. That absence can only mean "no identity", never "detached", because
engine and UI assemble in one binary over the in-memory transport — there is
no peer that ships the old shape. A future out-of-process engine with
version skew would need an explicit shim (as `changes/sync.rs` carries for
error codes) and its own decision.

## chat-controls-changes-reuse-one-canonical-working-tree-tab

The Chat Controls Changes entry opens — or re-aims and re-activates — one
canonical working-tree diff tab per panel key, tracked in a Shell-side
registry (`panel key → diff id`) that dies with its tab. Reuse is keyed on
the panel alone; the registry stores no checkout identity, because the
`Changes` entity already re-resolves its content against the selected chat
(`checkout_id` first), so a session-worktree remount re-aims the same
entity where a destroy-and-recreate would leave a dead tab and a duplicate
view. Opening the pane for the diff rides the existing in-memory
`SessionPanels` flag and never writes the device-persisted Chat Controls
open preference.

Rejected: reusing by scanning the open diffs for a WorkingTree scope (the
`+` menu's fresh tabs start on WorkingTree too — the first click would
hijack a tab the user deliberately opened separately); storing checkout
identity in the registry and rebuilding on mismatch (same dead-tab +
duplicate outcome after a worktree remount); an `is_canonical` flag on the
`Changes` entity (pushes a Shell bookkeeping concern into the entity); and
letting the canonical tab's own subscription feed the summary (the summary
must show statistics with no tab open).

## checkout-diff-watch-gates-on-head-identity-too

Partially superseded for what else the gate reads by
[checkout-diff-watch-gates-on-the-summaries-too](#checkout-diff-watch-gates-on-the-summaries-too).

`WatchCheckoutDiffs` frames a checkout when its content checksum OR its head
identity (`branch`, `headSha`) moved — not on the checksum alone. The
checksum stays content-only (`sha256(keying_sha ‖ NUL ‖ mode ‖ baseRef ‖
patch_bytes)`): it keys the UI's parsed diff, the Changes row keys, and the
file-text staleness checks, none of which a renamed HEAD moves. A
same-commit switch (`git switch -c`, a sibling branch sitting at HEAD,
`git switch --detach HEAD`) rewrites `.git/HEAD` and nothing else, so under a
checksum-only gate the frame was dropped and every label that reads off
frames — Chat Controls' branch line, its detached short SHA — kept the old
branch until the next content change. The coverage is a real subscription
(`watch_frames_a_same_commit_branch_switch_and_detach`), which times out
under the old gate; the one-off `GetCheckoutDiff` read the identity labels
first shipped with says nothing about what the stream delivers.

Rejected: folding `branch` into the checksum (a label rename becomes a new
content key, so every checksum-keyed parse, row key and scoped re-fetch
redoes work whose result did not change, and `stale` reports a content
change that never happened); emitting on every re-capture (a frame for
every fs event or poll, changed or not); and a separate identity stream (a
second subscription and freshness model for labels that ride the diff frame
anyway).

## checkout-diff-watch-retires-an-unreadable-checkout

Extended for how the first failing read is triggered by
[checkout-diff-watch-probes-root-presence](#checkout-diff-watch-probes-root-presence).

A `WatchCheckoutDiffs` checkout that stops being readable — its directory
moved away, its `.git` removed — leaves the stream instead of leaving its
last frame standing. One failed capture only schedules a deciding second
read; when that fails too, the stream carries a replace-all list of what
remains, built from fresh captures of every checkout the watch still counts
as live (one that cannot be read for that list leaves with it, a re-check
queued, so the list and the watch's own bookkeeping agree). Consumers fold
a list as replace-all, so the stale statistics, the branch line and the
clickable entry all go — an inaccessible folder is a named state (PRD
§6.4/§8) — and the checkout returns as an ordinary frame if it reads again.

Rejected: skipping failed captures (what the watch did — the space row's
`git_detected` is stamped only at space creation, boot and Turn admission,
so nothing else would ever tell the summary); a tombstone frame type (a new
wire shape for one transition, where the contract's list frame already
means "this is everything"); retiring on the first failure (a repository can
be mid-operation for a single read, and the summary would blank and stay
blank until the next event under that root); and the UI probing the
filesystem at render (the workspace filesystem is the engine's, and a
missing directory is only one of the ways a checkout stops being readable).

## stream-receiver-drop-cancels-server-side-at-once

Every stream the `RpcClient` opens — `subscribe` and `subscribe_checked`
alike — arrives as a receiver (`RpcSubscription`) that sends `{id, cancel}`
from its own drop, so the server aborts the stream's task the moment its
last reader goes. `subscribe` used to return a bare channel receiver whose
cancellation was lazy: the connection reader noticed the dead channel only
when it next tried to forward an item, so an idle stream kept its
server-side task alive — and with it whatever the service held to serve it.
For `WatchCheckoutDiffs` that defeated the shared watcher's whole economy:
closing the Chat Controls panel (or the Changes pane) left the engine's
notify watcher armed until the checkout next changed, the opposite of
"stops with its last subscriber".

Rejected: keeping the lazy cancel and fixing only the checkout-diff watch
(the same leak sat behind every replaced per-chat watch — transcript, queue,
change set, usage — on every chat switch); detecting the closed receiver
from the reader without a frame (a futures channel sender cannot report its
receiver's liveness without sending to it); and a connection-level
unsubscribe call (the cancel frame already exists — a guard on the receiver
makes "dropped means done" true by construction).

## checkout-diff-watch-gates-on-the-summaries-too

The `WatchCheckoutDiffs` gate reads the checkout's summaries as well as its
content checksum and head identity: the per-file summaries, the addition and
deletion totals, and the `truncated` flag. The patch caps at 3 MiB, cut
between file sections, and the checksum is taken over the capped text — so a
file added past the cut (one sorting after a change big enough to fill the
cap) leaves the patch byte-for-byte the same while the summaries move. Under
the earlier gate that frame was swallowed, and the Changes summary kept
showing the first state's file count and totals. The checksum itself stays
content-only, for the reasons the head-identity entry gives: it keys the
parsed diff and the staleness checks, and an unseen file moves neither.

Rejected: folding the summaries into the checksum (a statistics-only change
becomes a new content key — every checksum-keyed parse and row key redoes
work whose result did not change, and `stale` reports a content change that
never happened); raising or dropping the patch cap (the cap is the memory
bound that makes a huge diff servable at all); and letting the UI poll
`GetCheckoutDiff` for fresh counts (a second freshness model beside the
stream the summary already reads).

The same review pass fixed the retirement list's bookkeeping: a capture the
replace-all list publishes now becomes that checkout's last frame, so a
checkout that changed unseen, was published by the list, and reverted before
its own next read still frames the revert instead of being filtered as a
duplicate of a frame the UI never got.

## one-checkout-identity-for-frames-spaces-and-chats

The checkout identity `sha256(deviceId ‖ NUL ‖ git_dir)` hashes the git dir
in component form, and every carrier mints it the same way: a `CheckoutDiff`
frame (watch or one-off), its space, the space's chats and the
`ConversationSourceContext`. That makes the Changes resolution's first key —
`checkout_id` — the one that reaches a chat whose project folder sits inside
a repository (the `frontend/` of a monorepo): its frames' `cwd` is the
workdir root, which neither cwd key can equal. A chat that carries no
identity inherits its space's at boot and whenever the space's identity is
minted — the row `create_chat` would write for that space today.

Rejected: hashing libgit2's `Repository::path()` raw, which is what the
frames did — it keeps a trailing separator, so no frame ever carried a
space's or a chat's id and the key was dead on every checkout, unnoticed
because a project folder that is the workdir root still resolves by `cwd`;
stamping frames with the addressed space path as `cwd` instead (threads the
request path through the capture, changes what `cwd` means on every frame,
and two spaces on one repository would still upsert into one frame by id);
and the UI matching a chat's `cwd` by prefix against the frames' workdir
roots (a path heuristic in the UI for what the engine already knows as an
identity, and wrong for a nested repository).

## retry-now-names-the-backoff-it-answers

`RetryTurnNow` takes `{chatId, retryId}`, and every `TurnRetryNotice`
carries the `retryId` of the one backoff it announces — a process-wide id,
never reused, because a chat's own counter would start over with a reloaded
chat runtime. The runtime wakes a backoff only when its id matches, so a
click drawn for one sleep and landing after the next failure armed another
reaches nothing. A request without the id is `BadParams`, not a wake.

The earlier entry held that a weak token alone kept a late click from waking
a later retry. It did not: the weakness only outlived the sleep. Between a
banner's draw and its click's landing, that sleep could end and the next
failure arm a new one under the same chat, and a chat-scoped wake cut short
a wait the user never asked to skip. The UI now clears only the banner whose
backoff accepted the click, for the same reason in reverse — the reply to an
older click must not wipe a newer backoff's banner.

Rejected: waking whatever backoff is current (the race above); keying the
notice on `attempt` (it counts from 1 again for every request and every
Turn); and a per-chat counter (not unique across a reloaded chat runtime).

## checkout-diff-watch-probes-root-presence

Every watched root's presence is probed — one `stat` — at the polling
cadence, fs-covered or not, and a probe that finds a root arrived, gone, or
replaced makes its capture due at once. A root found gone or replaced also
loses the coverage the map recorded: it joins the polling fallback, and the
watch possibly still on its path is torn down by the sync batch that
re-attaches the directory standing there now.

The retirement entry's second failing read assumed the first one would be
triggered — by an fs event on a covered root, by a poll on an uncovered one.
Neither happens when the watcher's own root moves away on Windows: notify's
backend completes the pending read with an error it never forwards, re-arms
a read that fails on the dead handle, and reports nothing, so the map still
believes the root covered and its last frame stands until an unrelated event
arrives. The subscription test that retires a moved-away checkout was green
on macOS and Linux and timed out on Windows.

That a directory still stands is not the whole question, though. Between two
probes a checkout can leave and another take its path, and a probe asking
only that calls the root steady while the watch on its path still belongs to
the directory that left — on Windows, dead with it. So the probe compares
identity: birth time with device and inode on Unix; the birth time alone on
Windows, where std's stable metadata carries no file id — which leaves one
hole it cannot close, where NTFS's tunneling hands a re-created directory
the birth time of the one it replaced. The first sight of a standing root is
no move (nothing was attached to another), and a repeated answer moves
nothing.

Rejected: treating a notify error as the signal (none is reported on this
path); a slow re-read of every covered root (a capture per checkout per
cadence, where a `stat` answers the only question — is the root still
there); retiring on the probe (the probe knows the directory, not the
repository: one bad capture still blanks nothing, and the two failed reads
stay the rule); re-attaching without an `unwatch` (FSEvents appends the
path again rather than replacing it, and Windows keeps the dead handle);
asking only whether a directory stands (a swap that completes between two
probes is then never told apart); watching each root's parent for the
replace (a watch per root under a watcher already rooted above it, for an
event whose shape is each backend's own — and the Windows silence this probe
exists for is an event not delivered); and the `windows_by_handle` file id
(an unstable std feature is not a dependency to take).

## checkout-diff-watch-opens-on-one-read

The list a `WatchCheckoutDiffs` subscriber opens on is the loop's own read.
The watch loop captures every checkout, folds each capture into the
bookkeeping that gates later frames, and hands the subscriber a frame
receiver subscribed the moment the read finished — no await between the two.
One read serves both, so a checkout the list carried is one the loop
carries: its leaving is a failed read the loop itself schedules the deciding
second for, and the frames that follow a list are exactly the changes
processed after it.

Read by the subscriber and then seeded into the watcher, the list and that
bookkeeping were two reads of one disk. A checkout moved away right after
its first frame was in the list and carried by nothing: no watcher was on it
yet to report the move, the map held no last frame for the probe's re-check
to retire, and the frame the list carried stood for good. The subscription
tests slept 400 ms before mutating to stay clear of the gap.

The opening read is read for everyone. Its list makes each capture the
checkout's last frame, so a change it finds — an edit whose event is still
inside the debounce, a checkout the map has just gained — would be told to
the subscriber that opened last and to nobody else: the recompute path's
own read then finds nothing to send. The capture goes out to the
subscribers already on the stream as well. A capture that fails is the
other way round: it clears nothing, or nothing is left for the deciding
read to retire and the earlier subscribers keep the frame of a checkout
that left for good — it queues the deciding read and leaves the frame on
record, and the retirement's replace-all list reaches them all.

Rejected: the subscriber reading its own first frame and asking the loop to
arm the watcher afterwards (the two reads above); buffering events while an
independent opening read runs (the watcher would be attached before the read
it must follow, and a frame replayed against a last frame recorded later is
out of order); keeping the fixed waits in the tests (they made the race
rare and proved nothing — the tests now mutate with no pause, on the
premise that the opening list is the watch's own record); leaving the
opening list private to its subscriber (the swallow above); and clearing the
frame when an opening read fails, as the replace-all list does (that list is
published to everyone; the opening list is not).

## provider-definition-and-key-land-as-one-operation

A user-defined provider's definition and its key are saved in one
operation, under one lock. `SaveCustomProvider {id, name, baseUrl,
defaultApi, key?}` lands the definition, then the key, and when the key's
write fails on an endpoint the call moved, restores the previous definition
before it reports. A stored key must never stay beside an endpoint it was
not saved for — the next request, or Test, would send it to that host. An
endpoint that did not move keeps the edit beside the key it already had.

One operation was not enough on its own: the definition is published before
the key is written, and every other reader of the pair — a probe from
another surface, a run's admission, the model-setup tool's probe, a title
task — runs in its own task and reads the two stores itself. Holding the
Settings page's own Test button back closed none of that. So one lock in
`ProviderAdapter` covers the operation, the restore included, and every
read that pairs an endpoint with a key: a reader sees both halves from
before a save or both from after it, and a save waits for the readers in
front of it. The Configure dialog still starts no probe and no second write
over its own save, as a matter of not reporting on a pair the user has not
seen land; the lock is what holds everyone else.

A definition new to the store takes no key it did not bring. A key filed
under its id belongs to a definition that is gone — a provider removed
since, or every custom definition a reset dropped — and was saved for that
one's endpoint. With a key typed and its write failing, the definition is
withdrawn rather than left beside it; with no key typed, the old one goes
before the definition lands, since nothing fails on that path to reveal
the mismatch. A new provider with no such key filed keeps its keyless
definition when its key will not write (it is simply unconfigured).

The Configure dialog used to make two calls and compensate for neither: the
definition landed, then `SaveProviderKey` failed, and the new endpoint stood
with the old key. The two files are separate by design — the live layer
holds no secret — so no single atomic write covers both, and the engine is
the only one positioned to put them back: the server runs each request as
its own task, so the restore happens whatever becomes of the caller.

Rejected: the UI restoring the endpoint itself (a caller that drops the
call mid-flight strands the pair — two writes with compensation, what
[goal-state-and-work-share-the-queue-journal](#goal-state-and-work-share-the-queue-journal)
rejected for the goal record: a crash or a drop between the writes exposes
the half-applied pair); writing the key first (a refused definition then
leaves a key saved for an endpoint that never landed — sent to the old host
instead, the same mismatch mirrored); a transactional store spanning the
two files (the live layer would hold the secret, or the credential store
the definition); documenting the window instead (every save that moved an
endpoint and failed its key wrote it); holding the page's probes back while
a save is in flight (the engine's other readers are not the page's to
hold); locking both stores across the save without the readers (a reader's
two reads can straddle the write — only a guard the reader holds makes them
one version); and treating a key stored behind a new definition as that
provider's (it was saved for an endpoint nobody can name).

## checkout-diff-watch-takes-its-watch-on-one-directory

An attach takes a root's watch on one directory: the one standing at the
path before and after the `watch` call. When the directory changed across
the call, the watch it took is not trusted — it is torn down and taken
again, up to three attempts — and a path still changing on the last of them
is left with no watch, on the polling fallback.

The presence probe cannot stand in for this. It reads the identity of the
directory at the path, and the identity read after the call already names
the newcomer: every later probe calls the root steady, the map keeps it
covered, and nothing polls a watch that is dead. On macOS, notify's `watch`
stops one FSEvents stream and starts another — watching since the moment it
starts, on a thread of its own — so the call reads the path more than once,
and a checkout swapped in under the same path while it runs can leave a
stream that reports nothing under that path again. The subscription test
that swaps a checkout in right after its opening list was green at rest and
timed out on macOS CI under load: the newcomer's own frame came from the
re-read that follows every attach, and the next change under it raised no
event. Run 16 at a time, that test timed out in 5 of 480 runs before the fix
— every one a call the swap landed inside, as 334 were — and in none of the
480 after it, 336 of whose attaches took the watch again, nor in 480 more on
the final build. Nothing tells the fatal calls apart from the harmless ones
by their duration.

Rejected: trusting the attach and leaving it to the probe (it reads the
newcomer's identity and calls the root steady); polling every covered root
forever (a capture per checkout per cadence, which
[checkout-diff-watch-probes-root-presence](#checkout-diff-watch-probes-root-presence)
rejected — and a poll beside a dead watch leaves the dead watch in place);
taking the watch again without an `unwatch` first (FSEvents appends the path
rather than replacing it, the reason the probe's re-attach tears the stale
one down); retrying without a bound (a path a script keeps swapping would
hold the attach batch, and with it every other root's attach, for as long
as it keeps changing); a second `watch` on every attach, swap or no swap (a
blocking handshake that can take seconds under load, doubled, where a
`stat` on each side of the call names the swap); and having the test wait
for the attach before it swaps (a fixed wait hides the race and proves
nothing, what
[checkout-diff-watch-opens-on-one-read](#checkout-diff-watch-opens-on-one-read)
rejected).

## main-window-opens-asynchronously

`open_window` hands back a task, and the main window exists only when that
task resolves — `Shell::new` and its `apply_keymap` run when the task
executes, no longer synchronously during boot. Boot's `set_menus` and
`activate` therefore wait for the open: the menu bar snapshots the keymap
at set time, so setting it before the window exists records the bindings
as they stood before `apply_keymap` ran and the ⌘-key equivalents go
missing on every start. Rejected: keeping `set_menus` and `activate` at
boot beside the other bootstrap calls — the pre-upgrade order, correct
only while the open was synchronous.

The reopen gate rides the same gap: between `open_window` returning and
its task running, `cx.windows()` is stale-empty, so two sources landing
inside it — a double Dock click, a notification click racing a Dock click
— would each pass the `is_empty()` check and open two main windows. The
open marks itself before anything can read that list, and an internal
detached wrapper clears the mark once the open settles, success or
failure alike: the gate never depends on what the caller does with the
handed-out task, and dropping that task cancels only the result handoff,
never the open. Rejected: gating the reopen on `windows().is_empty()`
alone (the stale gap double-opens), and letting the caller's task own the
open (a dropped task would strand the gate and silently refuse every
later Dock/notification rebuild).

## workflow-tool-requires-explicit-slash-invocation

`Workflow` mounts on an ordinary main-chat Turn only when its queued
`RunRequest.workflow_requested` is `true` — set by the composer solely on
an explicit `/workflow <task>` submission before slash normalization, and
defaulted to `false` everywhere else (`RunRequest`, `queued_run_request`,
goals, routines, subagents, and background workflow report Turns). The
boolean stays on that single logical Turn across automatic provider retries,
mid-Turn compaction, and restart recovery, and `assemble_main_context` feeds
both real Turns and `PreviewChatContext` (`next_request().workflow_requested`,
`false` when the queue is empty) from the same gate so `{{available_tools}}`,
actual tool schemas, and Context previews stay aligned without widening
Plan Mode, Provider Mode, or child runs. `Agent` stays mounted by default.
`WORKFLOW_BLOCK_HEADER` remains model instruction and UI `Workflow` chip
metadata only; `prompt_requests_workflow` matches the exact standalone line
solely for legacy pending/started queue migration (excluding `workflowResult`
reports and goal continuations) and user message edits (`Queue::edit` and
`EditLastMessage`). Background failure reports explicitly state that
`Workflow` is unavailable in the report Turn and instruct the model to
surface a copyable `/workflow Resume run <runId>` command rather than
attempting a tool call or claiming automatic recovery.

Rejected: unconditional default mounting on every main-chat Turn (carries
`Workflow`'s schema and two-step example into ordinary conversations and
lets the model launch costly background orchestration unprompted); a
chat-level sticky toggle or "enable for the rest of the chat after first
`/workflow`" (leaks authorization onto subsequent ordinary Turns and adds
extra persisted chat state); scanning model-visible prompt text on every
Turn (skills, routines, background reports, or quoted text can place the
marker line into a prompt without an explicit user `/workflow` command);
and hiding `Workflow` only in UI or Context reports while keeping it
mounted (makes reports disagree with real model capability).

## mcp-presets-are-a-compiled-catalog

`2bac43f6`. The 19 services across five fixed categories (`Development`,
`Docs`, `Database`, `Deployment`, `Collaboration`), their order, and every
fixed target — HTTPS URLs, optional read-only query flags, the Figma
loopback address, and pinned `npx` arguments — are compiled into the
engine. The UI carries only the icon and copy keyed by id, driving endpoints,
auth host allowlists, key links, categories, and Node minimum versions from
the engine's `PresetView`. Rejected: a remote catalog, which would let a
changed entry redirect a credential or run a new local command without a
release's review, and a client-supplied target, which would turn the
settings RPC into an open proxy. Every service declaring an `Auth` spec
shares the generic OAuth engine; only a fundamentally different
authentication protocol extends connection code.

## mcp-presets-use-a-separate-private-store

`2bac43f6`, `e6ea6810`. Manual definitions are user-editable and exposed
by the settings RPC. Putting preset credentials in `mcp.json` would
expose them through those same paths, and its strict parse leaves no
field an older build would not reject. Matching by URL to migrate
existing entries would guess which account and custom headers the user
meant to keep. The engine leaves manual definitions intact, blocks
conflicting installations and keeps credentials and tool preferences
together in `mcp-presets.json`, under the provider credentials'
private-file policy. Rejected: an OS keychain, which would split a
configuration from its credential across two stores that cannot commit
together and would need its own migration and recovery. The cost stands:
the plaintext file is readable by other processes running as the same OS
user.

## preset-installations-commit-only-after-a-successful-probe

`add537a4`. A connection attempt holds its candidate credential in
memory until a temporary connection has listed at least one legal tool.
The commit lock then rechecks name ownership, installation identity and
cancellation, and one atomic replace saves configuration and credential
together. Rejected: saving first and rolling back on failure — the
rollback could undo a concurrent edit, and a failed replacement would
leave the user without the old account. A client that missed the final
frame rereads settings; treating a dropped reply as a request to undo a
completed write would race that read. Dropping the subscription cancels
the attempt.

## mcp-presets-authorize-through-public-client-flows

`d08a22fb`, `e9cf4fd5`, `2e3281d4`. GitHub signs in through the Device
Flow and OAuth presets sign in through dynamically registered OAuth clients
with a loopback redirect and PKCE. A build carries at most a public
GitHub client ID and Holt runs no login relay. Rejected: embedding a
vendor client secret, which is extractable from every installed binary, and
borrowing another application's client ID. Because servers such as
Supabase and Hugging Face return a per-installation `client_secret` from
dynamic client registration and reject public refresh requests without it,
Holt persists that server-issued `client_secret` alongside the installation's
refresh token in the private 0600 store rather than baking any vendor secret
into the binary. Authorization discovery and HTTP exchanges follow the
service's reviewed `issuers` list and require same-origin endpoints without
cross-origin redirects (see
[mcp-presets-allow-origin-scoped-oauth-endpoints](#mcp-presets-allow-origin-scoped-oauth-endpoints));
services with a fallback key path keep it for when browser login is
unavailable (see [mcp-presets-without-a-key-fallback](#mcp-presets-without-a-key-fallback)).
Recovery is explicit: an expired grant marks the row `needsAuth`, a Turn
never opens a browser, and a failed call is never replayed because a write
may have landed. rmcp's auth module logs exchange details at debug, so
both application log sinks drop its events even under `RUST_LOG=trace`.

## playwright-preset-pins-its-package-and-installs-nothing

`0af1a6c6`. Local presets (`playwright` and `chrome-devtools`) run one
reviewed `npx` package version with service-specific isolation flags, in a
fresh empty directory with a restricted environment. Holt checks for
Node.js meeting each preset's `node_min` (`20.0` for Playwright, `20.19` for
Chrome DevTools) and for npx, reports what is missing with the preset's
minimum version, and installs or upgrades nothing. Rejected: bundling or
auto-installing a runtime, a system change the user did not ask for; an
unpinned `latest`, which would let an upstream release change what runs
without review; and the user's everyday browser profile for Playwright,
whose signed-in sessions the agent's actions would inherit.

## mcp-grants-follow-the-mounted-installation

`5ef00497`. An MCP session grant matches the full tool name and the
installation that supplied it to that Turn. Manual tools have no
installation identity. The
same name can point at a different account after reauthorization. Looking
up the current installation when an approval settles could grant that new
account permission for a call still bound to the previous connection.
Clearing grants on a switch has the same race with pending approvals.
Binding grants to access tokens or connection versions would instead make
ordinary token refresh prompt again. The installation UUID survives an
ordinary token refresh and changes on replacement or reinstall. Toggling a
database preset's read-only mode (`readOnly`) keeps the installation UUID
but enqueues a per-installation grant revocation on the pool, which Turn
assembly drains to call `GateGrants::revoke_installation`, ensuring tools
previously approved under read-only mode ask again once writes are
enabled without making token refresh re-prompt.

## mcp-presets-allow-origin-scoped-oauth-endpoints

The generic OAuth engine pins each OAuth preset's allowed `issuers` (exact
scheme + host + port origin) and accepts any discovery, registration,
authorization, or token endpoint URL whose origin belongs to that list
with `RedirectPolicy::none()`. Rejected: maintaining an explicit static
table of every authorization, registration, and token endpoint URL across
10 OAuth services (27+ individual URLs) plus exact path matching, which
breaks whenever an upstream server rotates path segments while keeping the
same trusted origin. Requiring endpoints to match reviewed `issuers` by
origin preserves SSRF and authorization-redirect bounds with a single rule;
services whose upstream endpoints ever move off-origin require an explicit
catalog update.

## mcp-presets-without-a-key-fallback

`sentry` and `notion` offer browser OAuth sign-in without an inline API
key or personal-token fallback. Rejected: supporting Sentry's non-standard
`Sentry-Bearer` header path inside the generic `Target::Https` credential
plumbing or surfacing Notion's hosted MCP token path, which is restricted
to Business and Enterprise plans and rejects standard internal integration
tokens with unclear failures. Users requiring custom headers or plan-gated
tokens use `mcp.json` manual servers instead.

## mcp-presets-read-only-toggles-through-a-probe

Database presets (`supabase`, `neon`) install in read-only mode by default
via their server-enforced query flags (`?read_only=true` / `?readonly=true`)
and expose an `Allow writes` switch on `UpdateMcpPreset`. Switching
`readOnly` probes the endpoint with the requested setting and fetches the
live tool list before committing the toggle, returning the fresh
`tool_count` and queueing session-grant revocation
([mcp-grants-follow-the-mounted-installation](#mcp-grants-follow-the-mounted-installation)).
Rejected: saving `readOnly` optimistically and failing lazily on the next
Turn, which leaves UI state and tool counts out of sync when offline or
unauthorized; also rejected client-side tool-name filtering, because SQL
tools execute write queries unless enforced server-side. The trade-off is
that flipping `Allow writes` pays one network round-trip and temporarily
shows the row's testing indicator.

## text-selection-rides-gpui-kits-window-layer

Plain-text surfaces join GPUI Kit's window text selection —
`gpui_base::SelectableText` runs under a `TextSelectionLayer` mounted first
in the shell root — and the composer's Cmd+C reads that selection before the
transcript's. The transcript and the diff keep their hand-written
`markdown/selection.rs` until they move to the same kit participants: the two
systems coexist on purpose, and a press clears the other's selection, so copy
never arbitrates between two live selections. Rejected: growing the in-house
registry to every surface, which re-implements hit testing, word and paragraph
units, shift-click, select-all and edge auto-scroll the Kit already ships,
around a process-global registry each surface resets for all the others; and
moving the UI to another framework to gain selection, since nsh's desktop
selection is its own model over the same kind of text engine — the gap was
wiring, not the framework. The move it left pending landed as
[selection-participant-is-the-scrolling-surface](#selection-participant-is-the-scrolling-surface):
no hand-written registry remains.

## selection-participant-is-the-scrolling-surface

The transcript, every diff and every markdown preview join the Kit's window
selection as ONE participant per scroll container
(`markdown/selection.rs`, `SelectionSurface`), registered with the
container's whole content as its bounds. Its text elements report their
laid-out runs as they paint, and copy reads the shares they recorded.
Rejected: a participant per text element — the Kit retires a selection once
the participant holding either end leaves the window, and a virtualized list
unmounts rows as they scroll away, so a selection would die as soon as the
row it began in scrolled out, or lose that row's text on copy. Also rejected:
keeping the hand-written registry beside the Kit — two selection systems in
one window, the older re-implementing hit testing, word and line units,
shift-click and edge auto-scroll the Kit ships, around a process-global
registry every surface reset for the others. What stays Holt's own: a press
on no text starts no selection, the share an unmounted row lends to copy, and
the chip-to-Markdown copy projection.

## official-gpui-through-gpui-kit

Holt follows the Kit's default backend onto the official standalone GPUI
crates: gpui-kit 1.0 keeps `gpui-pre` as the feature name but makes it
select official `gpui` 0.3.0 (the Kit pins `=0.3.0`), so the move off the
Kit-maintained `gpui-pre` snapshots is a version bump with no import or
derive change — the Kit still re-exports `gpui-pre-macros` 0.3.16 behind its
facade rewrite, and Holt enables neither `component` nor `assets`, so none
of 1.0's component-level breaks apply. The requirement is `~1.0`: the Kit
promises its own API stable across 1.x but moves GPUI only in minor
releases, and `~1.0` turns the next GPUI into a manifest edit read against
the Kit's "GPUI upgrade" notes instead of a plain `cargo update`. Rejected:
staying on 0.13 (the snapshots carry no compatibility promise and the Kit
no longer ships them by default); `=1.0.0` (the committed `Cargo.lock`
already fixes the exact build — the manifest only has to gate minors);
switching to the `gpui-fast` backend in the same change (a second runtime
swap; it stays a one-feature experiment for later). Upstream brings the 42
Zed commits between the two snapshots: a per-window glyph cache, macOS
ending IME composition on mouse-down, a byte limit on images read from
files and URLs, a Wayland layer-shell fix and wgpu 31.

## storage-errors-surface-outside-the-queue

Errors surface where they belong, not where they propagate. The engine's
queue held every failure it carried — a queue record that could not be read,
written or confirmed, a goal record that could not be saved, a transcript
append that failed — in one queue-level `error`, and the composer's queue
panel showed that text under "Queue paused", so a full disk produced a
paused queue on a chat with nothing queued. The frame now carries queue
state only: `MessageQueue.storageError` is the storage failure (the pause
it holds is unchanged), a failed Turn's reason stays on its transcript row
— a panicking iteration lands there too, as an Error part, since it never
reaches the run loop's own error settle — and the panel opens for queued
work and its pause alone. The storage failure renders as the composer
notice, in the slot an action failure takes, with Continue as its action:
the save Continue attempts is what clears the failure, so the pause keeps
its two self-clearing paths
(ADR-attended-sends-run-through-a-paused-queue). Rejected: filtering the
single `error` field in the UI (the owner of a failure is engine knowledge
— the UI would be matching message text); an app-wide storage RPC (the
failure is per chat, caught where the first write fails, and the queue
frame already reaches the composer); a storage notice that lifts the pause
by itself on the next successful write (a third self-clearing path). The
legacy `error` field stays on the frame for older clients and is no longer
written.

## background-exited-rows-leave-the-list

An exited background process leaves the Chat Controls list on its own:
the UI's standing `WatchBackgroundProcesses` reader sends
`RemoveBackgroundProcess` for every exited `kind: process` row of every
frame — the exit frame and a resubscribe's opening snapshot alike — and
the engine's own bump delivers the frame without the row, which retires
its log tab with it. The registry keeps an exited entry until a remove
takes it: the exit notice is queued before the exit is visible
([background-exit-notices-ride-the-user-message](#background-exit-notices-ride-the-user-message)),
so the removal cannot race it, and a refused remove leaves the row and its
× in place for the next frame or a hand retry — nothing is dropped
locally. A workflow row is never touched; a run already leaves when it
settles ([workflow-runs-ride-the-background-list](#workflow-runs-ride-the-background-list)),
and this is the process row catching up. Rejected: keeping exited rows
until the user cleared them (what shipped — rows of finished test runs
accumulated under the chat with a gray dot nothing explained, read by
their author as a thing of unknown purpose); the engine dropping the
entry on exit itself (the remove would land ahead of the log stream's
`Exit` and the agent's `process_status` tail read, and the registry would
lose the retained-until-removed shape `RemoveBackgroundProcess` refuses a
running entry against); a grace period before removing (a timer per row
whose length nothing decides, and the row still reads as finished work the
user has to wait out); keeping the row while its log tab is open (a row
whose lifetime depends on which pane is showing — the tab closes with the
row instead, which is the trade the user picked); a clearer "done / exit
N" mark instead of removal (makes the row legible without answering why it
is still there).

## first-turn-background-is-spliced-at-admission

Task 10 (the orchestration RPC slice). A task's stored starting background
joins its FIRST turn only, judged at turn admission from the empty History
(`fill_first_background`), spliced into the LLM view only — never the
History — and a task's first send rides the requestId-deduplicated delivery,
so the created path and the already-continued path are ONE path: a
concurrent first create, or a retried one, replays the receipt instead of
sending the message twice. Rejected: passing the background from the
create call's created branch (the found branch then delivers through the
deduplicated path, and a create racing itself sends the first message
twice — exactly the duplicate the wire contract promises against); a
create-receipt ledger in the store frame (a second record for a case the
unique `(rootChatId, legacyDocId)` index already answers); writing the
background into the task's History (every later turn would re-copy it, and
the record would claim inherited context as its own conversation).
Consequences: a task interrupted before its first write re-rides the
background when continued; one interrupted mid-run does not — its History
is non-empty, and the model reads the History, the same shape as an
ordinary long conversation. The reply's source boundary is read from the
stored document, so a repeat query reports the cut its storage already
holds, never a fresh capture nothing stored.

## a-side-chat-is-a-task-with-a-root-source

Tasks 13–14 (the side-chat slices). A side chat is no separate entity: it
is a task whose source is `root`, minted by `CreateChatTask` at its FIRST
send — user-created, unmanaged, investigation ceiling — under the same
per-requestId creation lock and receipt as a continuation, with the main
chat's working directory prepared first and its effective History captured
as the background. The UI's drafts are local identities until that send
binds the engine's task id. Rejected: minting the task when the draft
opens (an abandoned draft would leave a record behind, and an empty draft
— which must cost no model request — would need a delete path of its own);
a full Session Fork as the side-chat shape (it brings the sidebar, a
working directory of its own, and delete semantics along, past what a
discussion under a main chat needs); a request-named working directory
(the side chat runs where the main chat runs, and the request's value is
never trusted). Consequence: the three refusals a create can meet are kept
apart on purpose — an unknown source chat, a chat with no conversation to
inherit yet, and a worktree that could not be prepared — because the third
says "retry" and the second says "say something first".

## a-share-carries-only-the-confirmed-payload

Task 16. Sharing a task's conclusion is one ordinary message on the root
chat's queue, through the entry every send takes: only the text the user
edited and confirmed goes, verbatim, deduplicated by requestId (a retry
replays the message id; the same id with another body is refused), and the
task is left exactly as it was. Rejected: an engine-written summary or the
task's transcript handed over as-is (the user could not edit what reaches
the main agent, and a private discussion would arrive unedited); a
dedicated injection path beside the queue (it would skip the queue
semantics and the script-authorization check every ordinary send passes,
and a share has no authorization of its own to carry).

## unread-is-a-comparison-of-two-persisted-values

Task 15. A task is unread exactly when its latest attention event names a
later id than the read cursor stored beside it — both in the record, so a
reconnected first frame counts the same unread set as the frame before it,
and `markRead` is bookkeeping with no revision binding. Rejected: counting
unread from the frames a client saw (a reconnect re-counts what the user
already read, and two views of one root disagree); folding the cursor into
the state machine (reading is not a state change, and a stale view's read
must be a no-op rather than a refused command).

## task-verdicts-name-the-task-they-answer

Tasks 21 and 23. A task run's waits on the user are keyed to the task and
the run that opened them: an approval records its opener and
`ResolveApproval` carrying `taskId`/`runId` is checked against it before
anything is consumed; a question ends the turn, the task parks on its card
with its slots given back, and only `SettleQuestion` naming that task
delivers the answer — to the task's inbox, never the root chat's queue. The
UI's controls strip sends the ids it rendered on every verdict and applies
a reply only to the item still shown. Rejected: addressing a verdict by
the approval or card id alone (two tasks asking the same question are
indistinguishable to a late reply, and the focused tab's answer could wake
the wrong one); routing a task's question through the root's queue (the
main chat's Turn would read and consume it); an "always allow" on the task
strip (a task run's ceiling is the root chat's to widen, not a side
panel's). Consequence: a stop retires the open cards and a restart keeps
no approval, so nothing is replayed against a run that no longer stands
behind it.

## managed-development-opens-on-the-users-own-message

Task 24. An independent discussion mounts one request tool, and the record
turns into managed development only when that request cites the entry id
of the user message that opened the current run — an id the run's
instructions alone state, so inherited material, tool output, and the
model's own messages can never be read as the ask. The record flips first
and is published, then the development run queues behind the asking one in
the same documents, and the asking run's completion starts that run
instead of counting as the managed work. A continued record never offers
the request: its ceiling is the role it was verified with. Rejected: the
model's judgment alone opening development (a discussion of someone else's
diff reads exactly like an instruction to implement it); a "start
development" button (it would open a managed record with no objective or
criteria — the contract comes from what the user asked for, which the run
has just read); flipping the record when the new run begins (a crash in
between leaves a queued development turn under a read-only record, the one
ordering where the turn runs with the wrong ceiling). Consequences: the
managed run mounts only the known-path writes and the command — never
delegation, workflows, background processes, routines, or MCP — and
finishes on `PendingCheck`, where `acceptCheck` passes it and a `send`
sends it back; the list publishes the objective and criteria for a managed
task only.

## known-writes-share-a-permit-and-commands-take-it-exclusive

Tasks 17–18. Every executor that changes a file — a main chat's Turn, a
subagent child, a task run, the user in the built-in editor — goes through
one coordinator keyed by canonical path inside a workspace (the checkout's
root, or the canonical directory without Git), in one lock order: the
permission gate first, then the workspace's SHARED permit, the path lock,
the version check, the write, and its record, in a critical section that
never waits on a user or a model. A call whose write set cannot be known
ahead — bash, an MCP tool — takes the workspace's EXCLUSIVE permit for its
window instead. Rejected: path locks alone (a command's write set is
unknown, so an edit could land under a running command); one global mutex
(unrelated workspaces would serialize behind each other); taking the
permit before the gate (a wait on the user would hold every writer in the
workspace); a lock inside each tool instance (the editor and a task share
no instance). Cost, accepted: a long command lowers write parallelism in
its workspace, and nothing in-process can isolate an external editor or a
remote side effect — the version check still refuses the stale write, it
just cannot name who moved the file.

## a-stale-write-is-refused-with-the-diff

Tasks 17 and 22. A write built on a version the file no longer holds is
refused and returned the diff of the disk against what the writer read;
the executor re-reads and redoes the change on the current content. When
the refused write would rewrite or bring back lines another side changed,
the overlap is recorded with both sides and the three versions, and the
same change again is frozen: the task parks on the conflict with every
permit and slot given back, and only the user's ruling moves it — checked
against the file before it applies. Rejected: merging the two versions
silently (data cannot prove two requirements compatible — a kept setting
and its deletion differ by exactly the lines each demands); last writer
wins (it loses the other side's work without a trace); waiting inside the
guard for the other side to finish (a wait on a model inside the critical section);
letting a re-read clear an overlap (the requirement did not go away, only
the bytes moved).

## an-undo-refuses-mixed-files-whole

Task 20. A Turn restore and a rewind read the write records as an interval
— another writer's change between an undo's own writes on a path is inside
what it would erase — and refuse such a file as mixed, naming the writer;
the confirm re-checks under the workspace locks and refuses whole before
anything is written. The records are the coordinator's log for this process
and the evidence documents on disk for everything before a restart.
Rejected: the content hash alone (a file that holds exactly what the Turn
left is writable by that check, whoever wrote those bytes since); applying
the clean files and skipping the mixed ones (the design's rule is no
partial deletion — half a rewind is a state no record describes); refusing
every undo while any task is stopped (a stopped task is not a rollback,
and its changes outside the interval are in the bytes going back).

## a-tests-verdict-is-earned

Task 19. A command's evidence keeps the command, its exit status, its
captured output, and the file versions it ran against, and reads `Passed`
only on a clean exit with an attributed source, a complete capture, no
gap, and files still at those versions; everything else — a failed
command, a truncated capture, a window another conversation also wrote in,
an unattributed source, a test gone stale, a failed evidence write — is
`Failed` or `Unverified`, never a pass. Each operation's evidence is
captured under the write guard, so it is that operation's, not a whole-run
diff credited to one side; content lands in a content-addressed store
before the document of digests commits, and a list never carries a body.
Rejected: a clean exit as a pass (a test that ran before the last edit
proves nothing about the tree it will be reviewed in); the Turn change set
as the evidence of a task's work (it is the net of every writer in the
run). A store that cannot be opened evidences nothing and never blocks the
work — the protection is the refusal, not the record.

## a-task-source-is-the-sources-own-conversation

Task 25. A new task opened from another task (`CreateChatTask` with the
`task` source) inherits the source's OWN conversation — its effective
History, read under the live run's persistence lock while a turn is in
flight — and never the background that task itself inherited; one
engine-authored source card ahead of it carries what the source published
at the cut (its title, its phase, a managed task's objective and
criteria), because a task's contract rides its system prompt and its
History never holds it. The source is admitted before the working
directory is touched, and who asks decides what is visible: the user may
pick any task of the root, an independent discussion included; the main
agent managed material alone. Every fresh requestId mints a new peer, and
only a replayed one returns the task its first attempt minted. Rejected:
flattening the source's inherited background into the new snapshot (each
hop of a task chain would carry one more conversation — the repeated
nesting the design tells this slice to limit; the new task can still ask
the main chat on demand); capturing the source's whole model-facing view
(the same growth by another door, and it would tie the new task's context
to whatever window the source happened to be given); nesting the stored
background documents themselves (a decode would walk a chain of
documents, and one damaged link would take every task below it down);
admitting the source after the directory preparation (a forged source
would then prepare a worktree for a request that mints nothing); keeping
a `task` source on `UnsupportedAction` (the source is served — an unknown
task is not "unsupported", it is not here). Consequences: the new task
starts user-created, unmanaged, and read-only with the source's
requirements version as its lineage, and a stop of the source reaches
nothing of it; a model cannot read a discussion at all — a task is no
Chat, so `read_chat` on its id answers "not found" — which is what keeps
the user's choice the only way its conversation leaves it.

The design also asks for the source's and the main chat's latest progress
on demand, without subscribing the new task to the later conversation. The
same boundary answers it: a turn reads its source's standing once, as the
turn starts — the title the source carries now, its phase and what it
waits for, and whether the main chat is in a Turn — and the system prompt
states it in a `## Source` section next to the reminder that nothing said
since the capture is here. Rejected: pushing the source's later turns into
the new task (a subscription by another name — the thing the requirement
excludes, and a stop of the source would then have to be reconciled);
copying the later turns into the next capture (there is no second capture
— the background is spliced at the first turn alone); leaving the model to
`read_chat` the main chat for it (a task is no Chat, so the source could
never be asked about itself, and the prompt is the one place every turn
is sure to read).

## a-dependency-wakes-once-and-judges-the-latest-records

Task 27. A task's `depends_on` is scheduling alone, judged at turn
admission from the prerequisites' LATEST records — a prerequisite counts
as passed only while its record still shows `Passed` with a verdict bound
to its own revision, so an objective revised after its pass blocks its
dependents again. An unmet prerequisite parks the driver holding the turn
with no slot taken, and the pass of a prerequisite (the user's check
today; the review verdict calls the same transition) wakes each parked
dependent exactly once — the wake is edge-triggered on the queued
prerequisite wait, so a repeated pass, a stopped dependent, and an
application restart restart nothing. A prerequisite's failure or stop
propagates nothing: the dependent keeps waiting and naming it, and the
user decides. Rejected: a remembered per-edge version (a second record to
keep in step with the revision the record already carries — the latest
record IS the version); waking on every state change of a prerequisite
(a dependent would start after a failure eased into a re-run without any
pass — the pass is the only event the design lets wake it); reviving the
wait at boot from the stored wait reason (已停止、未开始和待审核项不自动
执行 — a restart keeps the records, not the drivers, and the next
admission judges afresh); cancelling dependents on a prerequisite's
failure (§3.5: 不递归取消 — the failure is the prerequisite's news, its
dependents' reason to show, not a command); storing the wake in the
record (a parked wait is one driver's fact — the record already carries
the reason, and a stored wake would replay across a restart exactly once
too many). Consequences: a dependent parked on a failed prerequisite
stays parked until the prerequisite passes or the user moves it, and the
wait's reason names the prerequisite whose own record shows why.

## dispatch-is-an-ordinary-main-turn-surface

Task 28. In ordinary main-chat Turns, the model coordinates background work
directly through `list_tasks`, `create_task`, `supplement_task`,
`adjust_task`, and `stop_task` — gated by one shared predicate (`mounts`) read
by both `assemble_main_context` and `PreviewChatContext`, excluded from
explicit `/workflow` turns, workflow result reports, Plan Mode, Provider Mode,
Goal continuations, Routine runs, subagent children, and task runs. Mutating
calls compose the same source admission, background capture/creation,
`send_supplement`, and `stop_task` services as user RPC commands, check
`managed` and `targetRevision`, report true phase-specific destinations, and
deduplicate per `(request_id, action)` in persisted `ToolReceiptRecord`
entries (`state.json`) so identical retries replay without bumping revision or
failing stale-revision checks while conflicting arguments are refused.
`list_tasks` reveals only managed tasks, their touched files from
`EvidenceStore`, and undecided write overlaps from `RootConflicts` (redacting
non-managed peers), so the main agent judges requirement compatibility or
escalates to `ask_user` rather than overwriting silently. Rejected:
inferring dispatch or workflow authorization from prompt prose (prose can be
quoted or spoofed, whereas `RunRequest::workflow_requested` and queue item
kinds are engine-owned); duplicating task creation/delivery/stop pipelines
separate from RPC commands (would split source admission, receipt, and
lifecycle invariants); exposing unmanaged user discussions in `list_tasks`
or `sourceTaskId` (violates private side-chat isolation); or deduplicating on
raw `request_id` alone across actions and arguments without persisted
`(request_id, action)` receipts (retrying `adjust_task` or `stop_task` after
a revision bump would fail stale-revision checks or miss argument
mismatches). Consequences: executors never mint tasks or self-start
workflows, direct user stops and requirement revisions take precedence, and
tool availability in Context previews stays identical to real Turns.

## a-busy-reply-rides-its-own-main-timeline

A busy-time reply never writes the main chat's History or holds its execution lock. It runs as an ephemeral non-main runtime seeded from the safe History snapshot and current managed summaries, then persists one ordered timeline record (`timeline/<id>.json`) that the main model absorbs at the next complete turn boundary through a single cursor and stable hidden marker. Rejected: concurrent writes into the main History (unpaired tool calls, compression/replay corruption) and blocking the user behind the main Turn or task slots. The same timeline carries task reports; bodies stay out of list frames and are read by root+id only.

## review-commits-verdict-and-report-together

The independent review is bound to `(taskId, revision, runId, evidenceDigest)` and runs outside the main lock with its own cancellation and 120-second timeout. The verdict, `needsUser`/rework/approve report, timeline row and deterministic rework input commit atomically only after re-checking cancellation, target revision/run, evidence digest, and file versions; executor summaries are clues, not proof. Rejected: trusting the executor's claim or broadcasting a terminal-only result that can be lost on reconnect. Failed/stale/forged/empty verdicts remain visibly at the user's check; rework caps at two automatic passes on the same task identity.

## overall-check-freezes-the-task-set

An on-demand overall check freezes the request-time managed task set, revisions, and evidence and reports each item as verified, running/pending, stale, or missing evidence; the user RPC and the main agent's `request_overall_check` tool share the same service. Rejected: a live aggregate view (new work or later edits would silently change what was checked) and letting one passing item imply combination success. Independent discussions never enter the frozen set; new work never mixes into a started check.

## busy-replies-are-read-only

The 2026-12-22 multitask GUI report. A busy-time reply mounts `list_tasks`
alone. It answers progress questions beside the running Turn but cannot
create, supplement, adjust, stop, or review tasks; work that changes tasks
must take the explicit main-chat queue, whose serialized main Turn remains
the only mutating dispatcher. Rejected: keeping the mutating dispatch tools
on the busy runtime (its safe snapshot includes the in-flight request, so a
second model can repeat the same creates); semantic objective deduplication
(two equal objectives may be intentional, and only the engine's request
receipt is an idempotency boundary); and classifying questions versus work
requests from prose (authorization cannot rest on guessed intent). This
changes tool capability only: [a-busy-reply-rides-its-own-main-timeline](#a-busy-reply-rides-its-own-main-timeline)
still owns the independent timeline, and confirmed side-chat shares still
go through the same ordinary-send route.
