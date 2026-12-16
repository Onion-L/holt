# Task orchestration

One stable task identity per piece of delegated work under a main chat, driven
over RPC: a finished ordinary child call continues into its task, commands move
one task or the collection, and two read-only watches carry the task list and a
task's messages. The engine verifies everything a continuation claims — root
ownership, the record's role, the requestId, the target revision; the UI only
calls RPC.

Not here: the task record's storage layout and the state machine (see
persistence), the per-task run environment and the driver that serializes its
turns (the orchestration modules under `crates/engine/src/orchestration/`,
owned by persistence's task-collections row), and the subagent records a
continuation verifies against (see subagents).

## Responsibilities and sources of truth

| Part | Responsibility | Source |
| --- | --- | --- |
| Continuation | `CreateChatTask` consults the unique `(rootChatId, legacyDocId)` index first — a bound document RETURNS to its task whatever its records look like now — and verifies a still-unbound child from the chat's own call records before capturing its effective History as the immutable starting background; the first send rides the requestId-deduplicated delivery, so concurrent first creates land on the same task with the message sent once. The reply's source boundary is read from the task's stored background document — a repeat query reports the cut its storage holds | [`crates/engine/src/rpc/orchestration.rs`](../../crates/engine/src/rpc/orchestration.rs) (`create_chat_task`), [`legacy.rs`](../../crates/engine/src/orchestration/legacy.rs) (`continue_child`, `indexed_task`), [`inbox.rs`](../../crates/engine/src/orchestration/inbox.rs) (`deliver_supplement`) |
| Commands | `CommandChatTask` validates root ownership and the target revision (an expired one refuses with the `staleTask` code) before routing: `send` delivers a supplement, `stop`/`continue` run the lifecycle's orderly stop and explicit continue; the collection-level actions are refused with `unsupportedAction` until their slices | [`crates/engine/src/rpc/orchestration.rs`](../../crates/engine/src/rpc/orchestration.rs) (`command_chat_task`, `require_current_revision`), [`lifecycle.rs`](../../crates/engine/src/orchestration/lifecycle.rs) (`stop_task`, `continue_task`) |
| Task list | `WatchChatTasks` opens with the full snapshot (summaries with ledger-attributed spend, the root's parallel limit, the ended child documents the chat can continue — with the bound taskId where one exists) and refreshes per coalesced change on the collection's commit watch or the chat's transcript watch | [`crates/engine/src/rpc/orchestration.rs`](../../crates/engine/src/rpc/orchestration.rs) (`watch_chat_tasks`, `TaskListWatch`, `continuable_docs`), [`store.rs`](../../crates/engine/src/orchestration/store.rs) (`TaskCollection::subscribe`) |
| Task messages | `WatchTaskMessages` streams one task's transcript under the shared reset/delta contract, re-reading the task's document on fs events (poll backstop); a continued legacy child's finished document rides ahead as the read-only prefix, stitched by the entries' stable ids | [`crates/engine/src/rpc/orchestration.rs`](../../crates/engine/src/rpc/orchestration.rs) (`watch_task_messages`, `watch_task_transcript`) |
| Wire types | Request/reply shapes for the four methods, camelCase throughout; the tagged action keeps task-level and collection-level targets distinct, so a mixed target cannot be spelled | [`crates/rpc/src/orchestration.rs`](../../crates/rpc/src/orchestration.rs) (`CreateChatTaskRequest`, `ChatTaskAction`, `TaskListFrame`) |
| Task tab (UI) | One right-pane tab per finished child record, opened from the Subagent tab's continue entry — rendered only when the record is offered in `continuable`, so ineligible records get no entry and no input. Before the first follow-up the tab shows the finished document's transcript as the read-only prefix and the first send rides `CreateChatTask`; after it the tab is keyed by the task — the merged message watch feeds the transcript, further sends ride `send`, and the tab's own stop and continue carry the row's `targetRevision` (an expired one surfaces the `staleTask` refusal on the tab). Closing the tab or the pane sends nothing; the input, focus, stop, and continue belong to the tab, never to the main composer. The record's status reads the cached root-list frame (whose watch follows the selection), so a stale view can be refused rather than act unseen | [`crates/ui/src/shell/task_tab.rs`](../../crates/ui/src/shell/task_tab.rs) (`TaskTab`, `Shell::add_task_surface`), [`task_state.rs`](../../crates/ui/src/shell/task_state.rs) (the view the tab pins) |
| First-turn background | The stored starting background joins a task's FIRST turn only, judged at admission from the empty History (ADR-first-turn-background-is-spliced-at-admission) — what makes the first send requestId-safe while the inherited context still reaches the executor's first request | [`driver.rs`](../../crates/engine/src/orchestration/driver.rs) (`fill_first_background`), [`inbox.rs`](../../crates/engine/src/orchestration/inbox.rs) (`compose_inbox_turn`) |

## Runtime path

1. A parent Turn finishes an ordinary child; its settled spawn chip sits in the
   parent transcript. `WatchChatTasks` verifies the record (role, ceiling,
   settled end, no structured contract) and offers it in `continuable` — the
   entry the Subagent tab's continue button reads; clicking it opens (or
   returns to) the one task tab for the document.
2. `CreateChatTask` runs: the index decides first — a bound document returns
   to its task; a still-unbound one is verified, its background captured and
   trimmed to the executor's context window, and the task minted — and the
   first message is delivered under the requestId, deduplicated on replay.
   The reply names the task, whether this call created it, the requirements
   version, and the snapshot boundary its storage holds.
3. The driver admits the queued turn, splices the stored background into the
   executor's first request only, runs the read-only conversation, and settles
   the record; the usage books to the root ledger stamped with the task and
   run ids, and the task-list frame picks the spend up by reference.
4. Further sends go through `CommandChatTask`'s `send`; a stop and a continue
   run through the lifecycle. Every command re-checks root ownership and the
   target revision first; a stale one refuses before anything moves.
5. The watches ride along: the task list re-snapshots on collection or
   transcript changes; a task's messages diff per subscriber over the merged
   (prefix + own) view. Dropping either subscription cancels nothing that
   runs.

## Constraints, state, and failure behavior

- **Error kinds a client can branch on**: `staleTask` (expired
  `targetRevision`), `unsupportedAction` (declared actions no slice serves —
  collection commands, non-legacy sources). Storage failures, unknown roots
  or tasks, unconfigured providers, and unverified legacy records surface as
  plain failures carrying the engine's own message.
- **One task per continued document**: the store's `(rootChatId, legacyDocId)`
  index is unique; concurrent first creates race it and the loser returns the
  winner's task like a repeat query. A retry of the create replays the send's
  receipt instead of sending the message twice.
- **Eligibility is engine-verified**: a submitted role mints nothing; scripted,
  structured, running, cross-root, and unprovable records stay read-only. A
  fresh continuation is verified at send — a continuable entry for an
  unbound document is an offer, not a grant. An already-bound entry stands
  on the index even if the record was pruned since (the index gates
  creation only, like a repeat query).
- **Watches are read-only and disposable**: reconnecting opens with the
  latest state (the list's full snapshot, the messages' reset), the frames
  carry the shared transcript contract's stable ids, and a dropped
  subscription never cancels a run — commands are unary and already accepted.
- **The message watch polls what the run writes**: a task's run loads its
  documents per turn, so no in-memory watch is shared with it; the stream
  re-reads the transcript document on fs events over the task's directory
  with a poll backstop, and diffs per subscriber. The frame-size fallback of
  the shared differ applies unchanged.

## Verification

```sh
cargo test -p holt-engine --test all orchestration_task_rpc
cargo test -p holt-engine orchestration
cargo test -p holt-rpc
cargo test -p holt-ui orchestration_continue_ui
```

The RPC suite drives real Turns through the scripted provider: concurrent
first continuations land on one task with the background ahead of the first
ask and the child record untouched; the task list offers the ended child then
binds it, carries the ledger spend, and never ships old message bodies; a
reopened subscription holds the latest state in its first frames; wrong-root
subscriptions, expired revisions, and unsupported actions are refused without
running the model; stop and continue run through the command surface; a
replayed send is delivered once; the parent doc watch stays unaffected; and
the message frames follow the reset-then-delta contract with the legacy
prefix stitched ahead. The UI suite mounts the full Shell over scripted
streams: two follow-ups survive closing the last tab and reopening on the
same task with the parent transcript untouched; stop targets exactly the
focused tab and closing the pane sends nothing; an unbound tab's read-only
prefix outlives the Subagent tab it was opened from; a refused message keeps
its draft beside the Retry and the retry rides the original requestId; text
typed while a send is in flight survives that send's reply; a failing message
watch shows its standing error and heals on the retry's fresh reset; and
ineligible records and an old backend get no entry and no input.
