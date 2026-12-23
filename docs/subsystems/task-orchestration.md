# Task orchestration

One stable task identity per piece of work under a main chat, driven over
RPC: a finished ordinary child call continues into its task, the user opens
side chats from the main chat while it keeps working, a new task opens from
any task of the same root and runs as its peer, each task runs in its
own documents and asks or waits for the user where it runs, a discussion
turns into managed development in the same conversation, and the user
coordinates everything — list, locate, stop, continue, archive, share, and
settle the waits. The engine verifies each step's claims — root ownership,
the record's role and ceiling, the requestId, the target revision, the task
and run a verdict names, the dependency edges a creation names, and, for a
task source, whose it is and who may take it; the UI only calls RPC.

Not here: the task record's storage layout and the state machine (see
persistence), the per-task run environment and the driver that serializes
its turns (the orchestration modules under `crates/engine/src/orchestration/`,
owned by persistence's task-collections row), the subagent records a
continuation verifies against (see subagents), and the write guard, the
evidence, the conflict records, and the undo protection a development
task's writes go through (see write-coordination).

## Responsibilities and sources of truth

| Part | Responsibility | Source |
| --- | --- | --- |
| Continuation | `CreateChatTask` with a `legacyChild` source consults the unique `(rootChatId, legacyDocId)` index first — a bound document RETURNS to its task whatever its records look like now — and verifies a still-unbound child from the chat's own call records before capturing its effective History as the immutable starting background; the first send rides the requestId-deduplicated delivery, so concurrent first creates land on the same task with the message sent once. The reply's source boundary is read from the task's stored background document — a repeat query reports the cut its storage holds | [`crates/engine/src/rpc/orchestration.rs`](../../crates/engine/src/rpc/orchestration.rs) (`create_chat_task`), [`legacy.rs`](../../crates/engine/src/orchestration/legacy.rs) (`continue_child`, `indexed_task`), [`inbox.rs`](../../crates/engine/src/orchestration/inbox.rs) (`deliver_supplement`) |
| Side chats | The `root` source opens an independent side chat on the main chat: the chat's working directory is prepared first (through the same once-only session-worktree preparation a main Turn's admission uses, so a side chat and a concurrent main Turn prepare it once; a request never names a directory), then the main chat's effective History is captured as the background, bounded by the executor's context window. The task is minted user-created, unmanaged, with the investigation ceiling — read-only by default. Three refusals name their own reason: a source chat the engine does not hold, a chat with no conversation to inherit yet (nothing is minted, no model is asked), and a worktree that could not be prepared | [`crates/engine/src/rpc/orchestration.rs`](../../crates/engine/src/rpc/orchestration.rs) (`create_chat_task`), [`rpc/run.rs`](../../crates/engine/src/rpc/run.rs) (`resolve_task_cwd`), [`snapshot.rs`](../../crates/engine/src/orchestration/snapshot.rs) (`root_background`) |
| Task source | The `task` source opens a NEW task from another task of the SAME root (ADR-a-task-source-is-the-sources-own-conversation). The source is admitted first, before the directory is touched: a task this root's collection does not hold — another root's, a made-up, a path-shaped, an empty id — is a plain refusal that mints nothing. Who asks decides what is visible: the request is the user's own, and the user may pick any task of the root, an independent discussion included; the main agent's path reads managed material alone. The background is the source's OWN conversation — its effective History, read under the live run's persistence lock while a turn is in flight and off the settled document otherwise — and never the background the source inherited, so snapshots do not nest; one engine-authored source card rides ahead of it with what the source published at the cut (its title, its phase, a managed task's objective and criteria). The task is minted user-created, unmanaged, at the investigation ceiling, with the source's requirements version as `sourceRevision`; a fresh requestId always mints another peer, and only a replayed one returns the task its first attempt minted. The reply's boundary reports the cut's notices by kind — a compacted source, a background truncated to the window, calls the source still had open. A source that holds no conversation yet, or whose record cannot be replayed, refuses with its own reason. What the source went on to do is not copied: each turn of the new task reads its source's standing once, as the turn starts — the phase and what it waits for, and whether the main chat is in a Turn — and states it in the system prompt's `## Source` section, so the standing is current without a subscription | [`crates/engine/src/rpc/orchestration.rs`](../../crates/engine/src/rpc/orchestration.rs) (`create_chat_task`), [`snapshot.rs`](../../crates/engine/src/orchestration/snapshot.rs) (`visible_source`, `capture_task`, `source_background`, `source_card`), [`driver.rs`](../../crates/engine/src/orchestration/driver.rs) (`live_task_chat`), [`runtime.rs`](../../crates/engine/src/orchestration/runtime.rs) (`lineage_status`, `standing_word`) |
| Dependencies | A task's `depends_on` names same-root tasks whose work must pass before its turns are admitted (§3.5: 先满足依赖再分配名额). The edges are established at creation and checked against the collection's records — each target a task of this root (a cross-root or made-up id is the plain unknown-task refusal), a main-agent delegation may wait on managed tasks alone, and no edge names the task itself, repeats, or cycles through the records' own edges; the same check is the load-time rule, and a frame holding an edge the writer could not have committed blocks the collection. The source is lineage, never a dependency. Admission judges before any slot is taken: the first prerequisite whose record does not still show its work passed — `Passed` with a verdict bound to that record's own revision, so a prerequisite revised after its pass blocks again — parks the driver holding the turn, the record naming it (`waitingFor` `prerequisite`), no slot held; a queued rework names the prerequisite the same way (its wait may re-target to the prerequisite or the slot, never a run's approval), so a send-on-check behind an unmet prerequisite parks instead of dropping; a prerequisite's failure or stop propagates nothing, the wait just keeps naming it. A pass (today the user's `acceptCheck`; the review verdict calls the same transition) wakes the parked dependents, each of which re-judges from the latest records and proceeds at most once — a repeated pass, a stopped dependent, and an app restart revive nothing | [`dependencies.rs`](../../crates/engine/src/orchestration/dependencies.rs) (`validate_edges`, `unmet_prerequisite`, `prerequisite_passed`), [`store.rs`](../../crates/engine/src/orchestration/store.rs) (`validate_seed_dependencies`, `validate_frame`), [`model.rs`](../../crates/engine/src/orchestration/model.rs) (`TaskAction::WaitFor`, the queued-rework re-target), [`driver.rs`](../../crates/engine/src/orchestration/driver.rs) (`wait_for_prerequisites`), [`rpc/orchestration.rs`](../../crates/engine/src/rpc/orchestration.rs) (`command_chat_task`, the `acceptCheck` wake) |
| Dispatch | Ordinary main-chat Turns — and `PreviewChatContext` through the exact same `mounts` predicate (ADR-dispatch-is-an-ordinary-main-turn-surface) — mount `list_tasks`, `create_task`, `supplement_task`, `adjust_task`, `stop_task`, and `request_overall_check`, excluding explicit `/workflow` runs, workflow result reports, Plan Mode, Provider Mode, Goal continuations, Routine runs, subagent children, and task runs (dispatched tasks mount no dispatch or `Workflow` tools). `list_tasks` publishes managed task summaries only together with each managed task's touched files from `EvidenceStore` and undecided write conflicts from `RootConflicts` (`undecided_details`, redacting any non-managed peer so private discussions never leak), allowing the main agent to check overlapping edits and escalate unconfirmed conflicts to `ask_user` rather than overwriting. `create_task`, `supplement_task`, and `stop_task` share the same source admission, background capture/creation, `send_supplement`, and `stop_task` services used by user RPC commands; `create_task` mints `managed = true` (`MainAgent`, `Development`) with allowed `root` or managed `task` source, acceptance criteria, and same-root `depends_on`. `adjust_task` runs `ReviseObjective` (bumping `revision`, resetting `attempt`, clearing `review`, and re-queueing `PendingCheck`/`Reviewing` work into `TaskRunTable`). Every mutating call requires a valid target revision (`supplement_task`/`adjust_task`/`stop_task`), deduplicates by persisted `(request_id, action)` receipts (`ToolReceiptRecord`), and returns the task identity plus honest phase-specific destination | [`tools.rs`](../../crates/engine/src/orchestration/tools.rs) (`mounts`, `dispatch_tools`, `managed_view`, `create_managed_task`, `supplement_managed_task`, `adjust_managed_task`, `stop_managed_task`), [`snapshot.rs`](../../crates/engine/src/orchestration/snapshot.rs) (`admit_task_source`, `create_and_deliver_sourced_task`), [`inbox.rs`](../../crates/engine/src/orchestration/inbox.rs) (`send_supplement`), [`conflicts.rs`](../../crates/engine/src/orchestration/conflicts.rs) (`undecided_details`, `ConflictDetail`), [`evidence.rs`](../../crates/engine/src/orchestration/evidence.rs) (`EvidenceStore`), [`store.rs`](../../crates/engine/src/orchestration/store.rs) (`ToolReceiptRecord`, `tool_receipt`, `record_tool_receipt`), [`agent.rs`](../../crates/engine/src/agent.rs) (`assemble_main_context`), [`rpc/run.rs`](../../crates/engine/src/rpc/run.rs) (`preview_chat_context`) |
| Main send routing | `SendChatMessage` accepts an ordinary main-chat request (scripted Workflow authorization refused) and routes it once under its requestId (§3.4, tasks 29–30): the root's `state.json` send record stores the input fingerprint and destination (`queue` or `busyReply`), and the queue path is recorded and received in the same queue critical section with lock order queue → collection frame. Preparation (`driver_running`), execution, or queued work picks the busy-reply destination without queueing, steering, or cancelling the running Turn; background task runs never make the main channel busy. Storage failures, rewind hold/apply, and a settled paused queue keep the original queue path (old error, fence, and attended-send rules). A retry with the same id and content replays the recorded destination; changed content is refused. A queue receive failure keeps the record for retry; after restart, queue acceptance or a persisted user entry replays only the receipt, while an unconfirmed record waits for the user's continuation and never re-decides by current busy state. A confirmed share takes this same route | [`routing.rs`](../../crates/engine/src/orchestration/routing.rs) (`receive_ordinary_send`, `choose_destination`, `queue_accepted`), [`rpc/orchestration.rs`](../../crates/engine/src/rpc/orchestration.rs) (`send_chat_message`, `dispatch_ordinary_send`), [`store.rs`](../../crates/engine/src/orchestration/store.rs) (`SendRecord`, `SendDestination`, `record_send`, `send_record`), [`queue.rs`](../../crates/engine/src/queue.rs) (`has_storage_failure`, `protected_by_rewind`, `has_queued_work`), [`rpc/run.rs`](../../crates/engine/src/rpc/run.rs) (`attended_send`) |
| Busy reply | A `busyReply` destination starts an ephemeral, read-only `ChatRuntime` beside the main Turn: it reads the main chat's safe History snapshot plus the current work/managed summaries, mounts only `list_tasks` — never a task mutation or an overall check — uses the root model through the guarded transport, books usage under the root ledger as `busy-reply`, and never waits for the main execution lock or task slots. Its ordered question/answer/executed-actions record has a stable id under the requestId: an existing completed record replays with no model call, a failed record retries under the same id/request, a pending record from a previous process becomes a visible interrupted failure, and a restart never silently re-executes it. Failure never changes the recorded route to queue/steer | [`reply.rs`](../../crates/engine/src/orchestration/reply.rs) (`validate_ordinary_request`, `start_busy_reply`, `run_busy_reply`), [`agent.rs`](../../crates/engine/src/agent.rs) (`busy_reply`), [`rpc/orchestration.rs`](../../crates/engine/src/rpc/orchestration.rs) (`dispatch_ordinary_send`), [`usage.rs`](../../crates/engine/src/usage.rs) (`book_auxiliary_usage`) |
| Main timeline, reports and consumption | Busy replies and task reports are stored independently of the main History in intake order (`seq`): `timeline/<recordId>.json` bodies with metadata-only rows in `WatchChatTasks`, and `reports/<reportId>.json` bodies read by `GetTaskReport` (`reportId` or `recordId`) only under their owning root; independent discussions never enter the root's timeline. The main model absorbs settled records at the next complete turn boundary (before `prepare_next_turn` and at Turn start) starting only behind the single cursor, blocked by the first pending record, matching each marked question and its answer separately against History so a partial append resumes with the missing answer and actions. Context preview and side-chat/source snapshots reuse the same pending conversion without advancing the cursor; a report index row committed without its timeline mirror is repaired idempotently on the root's first open after restart; report updates/verdicts overwrite the stable report id and timeline row | [`timeline.rs`](../../crates/engine/src/orchestration/timeline.rs) (`absorbable_records`, `messages_for_record`, `pending_messages`, `absorb_into_main`), [`review.rs`](../../crates/engine/src/orchestration/review.rs) (`timeline_new_for_report`, `defer_review`, `submit_verdict`), [`store.rs`](../../crates/engine/src/orchestration/store.rs) (`begin_timeline_record`, `apply_task_action_with_report`, `publish_report`, `repair_report_timelines`, `GetTaskReport` over `report`/`timeline_record`), [`rpc/orchestration.rs`](../../crates/engine/src/rpc/orchestration.rs) (`get_task_report`, `dispatch_ordinary_send`), [`rpc/run.rs`](../../crates/engine/src/rpc/run.rs) (`continue_main_after_timeline`), [`snapshot.rs`](../../crates/engine/src/orchestration/snapshot.rs) (`pending_messages` in `root_background`) |
| Side entry (UI) | `/side [content]` in the main composer and the chat header's side-chat button each open a NEW draft tab; each draft carries a local identity until its first send binds the engine's task, so several unsent tabs keep their own text, attachments, references, and reading position. With content the draft seeds and submits once; without it an empty draft opens and nothing is sent. The directive never becomes a prompt and never queues, steers, or scripts. It is offered only for an existing chat the engine answered for; where it is not (the new-chat canvas, an old backend), `/side` is an ordinary message and the button is absent. The header button's badge carries the task list's attention count, visible with every panel closed | [`composer/slash.rs`](../../crates/ui/src/composer/slash.rs) (`parse_side`), [`composer/send.rs`](../../crates/ui/src/composer/send.rs) (`open_side_chat`, `side_offered`), [`shell.rs`](../../crates/ui/src/shell.rs) (`OpenSideChat`), [`shell/task_tab.rs`](../../crates/ui/src/shell/task_tab.rs) (`Shell::add_side_surface`), [`shell/tabs.rs`](../../crates/ui/src/shell/tabs.rs) (`render_side_chat_trigger`) |
| New task from a task (UI) | Two entries open a NEW peer draft — the button on every bound task tab, running or finished, and the action on every task-list row — and neither sends anything: the snapshot is fixed at the first message, never at the opening. The draft is a local identity carrying the source task and the title the entry met; it names its source and states the scope its first send shares — a whole independent discussion, spelled out as such, or a managed task with its contract. The source is followed as the list moves: nothing is declared while the root's list has not answered, and once a LANDED frame no longer holds the source the draft says so, keeps its text, and closes its send. The first send is one `CreateChatTask` naming the source task under the draft's own root however the selection moves; a refusal keeps the draft and its requestId for the retry, and the entry used again is another draft. The reply binds a NEW id — the source tab keeps its own — and the tab shows what came across and what the cut left out (the boundary's notices, in the client's own copy); a tab reopened from the list still names its lineage, which is the record's | [`shell/task_tab.rs`](../../crates/ui/src/shell/task_tab.rs) (`TaskTabOrigin::FromTask`, `TaskTabEvent::NewFromTask`, `Shell::add_peer_surface`, `source_standing`, `source_lines`), [`shell/task_list.rs`](../../crates/ui/src/shell/task_list.rs) (`chat_controls_task_row`) |
| Commands | `CommandChatTask` validates root ownership and — except for `markRead` — the target revision (an expired one refuses with the `staleTask` code) before routing. On one task: `send` delivers a supplement (on a task waiting for the user's check it is the "keep revising" and queues a rework pass), `stop`/`continue` run the lifecycle's orderly stop and explicit continue, `archive`/`unarchive` (archiving is open only to a stopped record with nothing undecided; it never starts or stops work and deletes no history), `markRead` (a view cursor, no revision binding — an event id older than the task's latest is a no-op), `share` (through the unified ordinary-send route), `resolveConflict`, `acceptCheck` (below), and `recheck` (clears the old conclusion from Passed/PendingCheck/user-wait, re-runs independent review on current evidence, and refuses independent discussions). On the collection: `setParallelRuns`, 1–8, this root's alone — it lands in the collection first, so it survives a restart, then moves the live table, and lowering it never kills a running task; and `overallCheck` (the frozen overall-check service) | [`crates/engine/src/rpc/orchestration.rs`](../../crates/engine/src/rpc/orchestration.rs) (`command_chat_task`, `require_current_revision`, `sync_parallel_limit`), [`store.rs`](../../crates/engine/src/orchestration/store.rs) (`set_parallel_runs`, `set_archived`, `mark_read`), [`lifecycle.rs`](../../crates/engine/src/orchestration/lifecycle.rs) (`stop_task`, `continue_task`) |
| Task list | `WatchChatTasks` opens with the full snapshot and refreshes per coalesced change on the collection's commit watch, the chat's transcript watch, or the root's conflict ledger: one row per task (the summary, the inbox digest, the ledger-attributed spend, the latest attention event beside the read cursor it is compared against — unread is a comparison of two persisted values, so a reconnected first frame counts the same unread set as the frame before it), the root's parallel limit, `counts` (running, waiting, queued, failed, unread, conflicts), the root's main-timeline index (metadata only — record id, order, kind, status, request/task/report ids; bodies read by `GetTaskReport`), the ended child documents the chat can continue with the bound taskId where one exists, and the root's undecided write conflicts as decision cards — references and short text only, never message bodies | [`crates/engine/src/rpc/orchestration.rs`](../../crates/engine/src/rpc/orchestration.rs) (`watch_chat_tasks`, `TaskListWatch`, `continuable_docs`, `conflict_cards`), [`store.rs`](../../crates/engine/src/orchestration/store.rs) (`TaskCollection::subscribe`) |
| Task list section (UI) | A Chat Controls zone for the selected chat, fed by the same cached frame as the header badge: one row per task with the honest status line (every wait names its reason) and the failure kind a failed row carries distinctly, an unread dot, a pending chip for the waits the user can settle, the parallel stepper (every step one command), archive behind a toggle, and a "new side chat" entry. Every row also carries the new-task-from-this-one action (above), which opens a draft and never locates the row's tab. Clicking a row LOCATES its tab without taking the keyboard focus. A refusal lands on the section's own error line; a failed list keeps its error; an old backend shows no section. A chat selected before `createChat` publishes its registry row does not subscribe early: the first local row retargets the watch once, so the engine's unknown-root refusal never flashes as a transient list error | [`shell/task_list.rs`](../../crates/ui/src/shell/task_list.rs), [`shell/task_state.rs`](../../crates/ui/src/shell/task_state.rs) (`root_list`) |
| Share | `share` hands a user-confirmed conclusion to the main chat: ONLY the payload — the text the user edited and confirmed, verbatim — goes, through the same one-shot ordinary-send route as any main message (`queue` when free, busy-time reply when busy) and carries no script authorization. Deduplicated by requestId with a stable `share-...` message id: a retry replays the message id and sends nothing twice, the same id with a different body is refused, and an empty body is a bad request. The task itself is left exactly as it was. The tab's share sheet previews the latest reply for editing behind a labelled entry; the task agent may direct the user to it but has no share tool; cancel and a focus change send nothing; the target is the task's root however the selection moves | [`crates/engine/src/rpc/orchestration.rs`](../../crates/engine/src/rpc/orchestration.rs) (`share_task_conclusion`), [`store.rs`](../../crates/engine/src/orchestration/store.rs) (`share_receipts`), [`shell/task_tab.rs`](../../crates/ui/src/shell/task_tab.rs) (`open_share_sheet`, `share_task_conclusion`) |
| Task messages | `WatchTaskMessages` streams one task's transcript under the shared reset/delta contract, re-reading the task's document on fs events (poll backstop); a continued legacy child's finished document rides ahead as the read-only prefix, stitched by the entries' stable ids | [`crates/engine/src/rpc/orchestration.rs`](../../crates/engine/src/rpc/orchestration.rs) (`watch_task_messages`, `watch_task_transcript`) |
| Task gates | A task run's waits on the user that outlive its turn are keyed to it. An approval a run waits on stays inside its turn; the opening records the task and the run, and `ResolveApproval` carrying `taskId` or `runId` is checked against it before anything is consumed — a verdict meant for another task refuses without touching the approval. A question is asked, the turn ends, and the task parks on its card with its slots given back; `SettleQuestion` with `taskId` addresses the task's own card (the task must be parked on exactly that question), and the answer is delivered to the task's inbox, never the root chat's queue. The two cards live apart — settling a question knows nothing of approvals and a verdict nothing of questions — and a stop retires whichever is open; a restart keeps no approval | [`gate.rs`](../../crates/engine/src/gate.rs) (`ApprovalOpener`, `OpenApproval`), [`orchestration/gates.rs`](../../crates/engine/src/orchestration/gates.rs), [`rpc/modes.rs`](../../crates/engine/src/rpc/modes.rs) (`resolve_approval`), [`rpc/providers.rs`](../../crates/engine/src/rpc/providers.rs) (`settle_question`), [`orchestration/driver.rs`](../../crates/engine/src/orchestration/driver.rs) (`UserWait`) |
| Controls strip (UI) | The tab's footer shows the task's first pending item — a pending gate, then its question, then its conflicts — rebuilt from the task's state every frame: the gated target with Allow once and Deny (no "always allow": a task run's ceiling is the root chat's to widen), the question's options one page per question, actionable only after the task row is `Waiting` on that exact card id (a transcript-first card stays hidden), the conflict's both demands and disputed place with keep-theirs or apply-mine. Every verdict names its target — the task, the run, the item — so a key or a click reaches exactly the task whose card it was; an item that left the state takes its affordances with it; a reply is applied only to the item it was sent for; a refusal keeps the note and shows the reason. The strip never takes the keyboard on its own; the note row owns an input of its own, so a draft follow-up never leaves as a denial's reason. Beside the strip the tab shows the supplement status: how many of the user's sends stand delivered — acknowledged and persisted, not yet read by a run — and nothing once every send was read. On a stopped/interrupted record the labelled Continue action is the resume entry, and the supplement line says it will read the delivered input; an ordinary send alone never revives the task | [`shell/task_controls.rs`](../../crates/ui/src/shell/task_controls.rs) (`TaskControls`, `control_for`, `pending_count`, `decision_params`), [`shell/task_tab.rs`](../../crates/ui/src/shell/task_tab.rs) (`Shell::decide_task`, `supplement_line`), [`composer/approval_bar.rs`](../../crates/ui/src/composer/approval_bar.rs) (`BarKind::Conflict`) |
| Managed development | An independent discussion may turn into managed development on the user's own word. It mounts one request tool, `request_development`, whose `messageId` must equal the entry id of the user message that opened the current run (an id only that run's instructions state) — inherited material, tool output, and the model's own messages can never start it, and a made-up id is refused. A granted request flips the record first — managed, the development ceiling, the objective and its criteria at a new revision — and publishes it, then queues the development run behind the asking one in the same conversation; the asking run keeps its read-only tools to its end, and its completion starts the managed run instead of counting as its work. The managed run mounts the known-path writes and the command behind the real permission gate and the write guard — never delegation, workflows, background processes, routines, or MCP. Its completion parks on `PendingCheck` for the user: `acceptCheck` closes the check as passed, a `send` sends the work back (the next rework pass on the same objective). A continued record never offers the request — its ceiling is the role it was verified with, so an old investigation stays read-only. `TaskSummary.managedSummary` (objective and criteria) is published for a managed task only; a discussion's text stays in its own document | [`orchestration/development.rs`](../../crates/engine/src/orchestration/development.rs) (`request_tool`, `request`, `development_instruction`), [`orchestration/model.rs`](../../crates/engine/src/orchestration/model.rs) (`TaskAction::StartDevelopment`, `AcceptCheck`, `SendRework`), [`orchestration/runtime.rs`](../../crates/engine/src/orchestration/runtime.rs) (`TaskRunLink::offer_development`, `instruction_id`), [`agent.rs`](../../crates/engine/src/agent.rs) (`assemble_main_context`, `development_tool_allowed`), [`crates/engine/src/rpc/orchestration.rs`](../../crates/engine/src/rpc/orchestration.rs) (`command_chat_task`) |
| Development in the tab (UI) | A managed task shows the managed chip and its contract (objective and criteria); at `PendingCheck` the input's placeholder asks what to change and a "Confirm done" button rides `acceptCheck`. The discussion, the direct request, and an old investigation read differently — the last two stay read-only with no check | [`shell/task_tab.rs`](../../crates/ui/src/shell/task_tab.rs) (`TaskTabEvent::Accept`, `managed_summary`) |
| Review and rework | Managed completion with real evidence (Development: at least one recorded command; Investigation: at least one completed research result) enters an independent review with its own cancellation token and 120-second timeout, outside the main execution lock/task slots. `review_input` collects the task's own changes/commands/research with file versions and an evidence digest, marks failed tests, missing test environments, later edits, missing evidence, and filters out other discussions; per-diff/output excerpt flags bound the prompt view without pretending evidence is missing — the reviewer can inspect full current files and relies on recorded command exit statuses, while genuine capture truncation or omitted material still blocks approval; the main model returns strict JSON (approve/rework/needsUser with cited evidence ids). Empty/malformed/forged/failed-test/blocked approvals defer visibly to `PendingCheck` with a `needsUser` report; commit re-checks revision, runId, cancellation, evidence digest and disk versions. Rework builds one deterministic input id per revision/attempt in the SAME task, retries the executor through the normal gate, publishes `rework` then fresh review reports, caps automatic reworks at two then parks on the user; stop cancels both in-flight review and queued rework, continue reopens a user wait from the latest requirements, and an independent discussion never starts review | [`review_input.rs`](../../crates/engine/src/orchestration/review_input.rs) (`build`, `parse_and_validate`, `still_current`), [`review.rs`](../../crates/engine/src/orchestration/review.rs) (`review_pending`, `defer_review`, `submit_verdict`, `cancel_review`, `cancel_all_reviews`), [`model.rs`](../../crates/engine/src/orchestration/model.rs) (`BeginReview`, `SubmitReview`, `ReviewDeferred`, `Recheck`), [`driver.rs`](../../crates/engine/src/orchestration/driver.rs) (`review_pending` after slots release), [`usage.rs`](../../crates/engine/src/usage.rs) (`UsageKind::Review`) |
| Overall check | `CommandChatTask::overallCheck` and the main agent's `request_overall_check` tool call the same service: freeze the request-time managed tasks/revisions/evidence (independent discussions excluded), classify each item as verified, running/pending, stale (latest report revision/file versions mismatch), or missing evidence, and publish one standalone `needsUser`/`approved` report under `overall-{requestId}` — never claiming combination success from one item. New work after the request is not mixed in; any missing test evidence is reported back with the normal approval/executor flow, and an overall check never blocks a single task's report or progress Q&A | [`review.rs`](../../crates/engine/src/orchestration/review.rs) (`freeze_overall_items`, `run_overall_check`, `latest_report_is_current`), [`tools.rs`](../../crates/engine/src/orchestration/tools.rs) (`OVERALL_CHECK_TOOL`, `overall_check_tool`), [`rpc/orchestration.rs`](../../crates/engine/src/rpc/orchestration.rs) (`ChatTaskAction::OverallCheck`) |
| Main timeline UI and composer routing | `WatchChatTasks` feeds the metadata-only timeline index; the UI reads bodies by root+record id (`GetTaskReport`) and caches/replaces them by id, then merges them into the main Transcript as synthetic entries keyed `timeline:<recordId>...` so streaming rows keep their ids while busy Q&A/reports splice in; reopen/reconnect never duplicates. A failed busy reply offers Retry (rebuilds the original `SendChatMessage` call with its requestId/attachments/options); a report row offers Open task (locates the original task tab) and Recheck (`CommandChatTask::recheck`). The composer sends ordinary main messages and confirmed shares through `SendChatMessage` (showing the landed destination: busy reply or queued); Enter is ordinary send, Cmd-Enter steer only on a live Turn, Alt-Enter or the live Queue button is the explicit old-queue path, which waits only for the main Turn and labels background tasks as independent; work conditioned on those tasks is dispatched with `dependsOn` rather than admitted early, and specialized modes, `/workflow`, skill mentions, new-chat first sends, empty Enter, stop, and newline semantics keep their paths; only an explicit `UnknownMethod` falls back to `QueueCommand` with the same identity, never a timeout | [`shell/task_state.rs`](../../crates/ui/src/shell/task_state.rs) (`timeline_fetch_targets`, `timeline_entries`, `timeline_views`), [`transcript/mod.rs`](../../crates/ui/src/transcript/mod.rs) (`sync` timeline merge), [`transcript/render.rs`](../../crates/ui/src/transcript/render.rs) (timeline actions), [`transcript/mod.rs`](../../crates/ui/src/transcript/mod.rs) (`RetryTimelineRecord`, `OpenTimelineTask`, `RecheckTimelineReport`), [`composer/send.rs`](../../crates/ui/src/composer/send.rs) (`queue_submission`, `on_submit_now`, `on_submit_queue`), [`composer/queue.rs`](../../crates/ui/src/composer/queue.rs) (`retry_submission`), [`shell/task_tab.rs`](../../crates/ui/src/shell/task_tab.rs) (`retry_timeline_record`, `recheck_timeline_report`) |
| Wire types | Request/reply shapes for the six methods, camelCase throughout; the tagged action keeps task-level and collection-level targets distinct, so a mixed target cannot be spelled; the conflict ruling and receipt, the shared receipt, busy/time/report timeline and report fields, the overall items, the per-operation evidence and conflict cards are records too | [`crates/rpc/src/orchestration.rs`](../../crates/rpc/src/orchestration.rs) (`SendChatMessageRequest`, `CreateChatTaskRequest`, `ChatTaskAction`, `TaskListFrame`, `TimelineRecord`, `GetTaskReportReply`, `TaskReportRecord`, `ConflictRuling`), [`crates/proto/src/orchestration.rs`](../../crates/proto/src/orchestration.rs) (`ChatTask`, `TaskSummary`, `ManagedSummary`) |
| Task tab (UI) | One right-pane tab per task — opened from the Subagent tab's continue entry, the header's button, or `/side` — rendered only where the engine offers the record, so ineligible records get no entry and no input. Before the first follow-up the tab shows the finished document's transcript as the read-only prefix and the first send rides `CreateChatTask`; after it the tab is keyed by the task — the merged message watch feeds the transcript, further sends ride `send`, and the tab's own stop, continue, share, and controls carry the row's `targetRevision` (an expired one surfaces the `staleTask` refusal on the tab). Closing the tab or the pane sends nothing; the input, focus, stop, and continue belong to the tab, never to the main composer. Its footer states that sends resolve the main composer's current model, names the access ceiling only once it is known (read-only, or the root permission for development), exposes the same native file/folder picker for per-draft references, and gives stopped/interrupted records a labelled Continue action. The record's status reads the cached root-list frame (whose watch follows the selection), so a stale view can be refused rather than act unseen | [`shell/task_tab.rs`](../../crates/ui/src/shell/task_tab.rs) (`TaskTab`, `Shell::add_task_surface`, `Shell::locate_task_surface`), [`shell/task_state.rs`](../../crates/ui/src/shell/task_state.rs) (the view the tab pins) |
| First-turn background | The stored starting background joins a task's FIRST turn only, judged at admission from the empty History (ADR-first-turn-background-is-spliced-at-admission) — what makes the first send requestId-safe while the inherited context still reaches the executor's first request | [`driver.rs`](../../crates/engine/src/orchestration/driver.rs) (`fill_first_background`), [`inbox.rs`](../../crates/engine/src/orchestration/inbox.rs) (`compose_inbox_turn`) |
| A development task's writes | The write guard, the evidence, the conflict records, and the undo protection are one subsystem of their own | [write-coordination](write-coordination.md) |

## Runtime path

1. The user opens a side chat — the header button, or `/side` with or
   without content. A draft tab opens; nothing is sent.
2. The first send rides `CreateChatTask` with the `root` source: the
   directory is prepared, the main chat's context captured, the task
   minted, and the message delivered under the requestId, deduplicated on
   replay. The draft binds the engine's task id. (A continuation runs the
   same path from a `legacyChild` source: the index decides first, and an
   unbound document is verified before its background is captured.)
3. A new task from a task takes the same first send from the `task`
   source — the entry on a task's tab or on a list row opened the draft.
   The source is admitted (this root's task, and managed when the main
   agent asks), the root's directory is prepared, and the source's OWN
   conversation is captured — under its run's lock while it is still
   working, so an open tool call becomes a state note and nothing is
   replayed — with the source card ahead of it. The task is minted as a
   peer, and the first message is delivered like any other. Nothing that
   happens to the source afterwards reaches it.
4. The driver admits the queued turn — same-root prerequisites judged
   first, a parked wait holding no slot until a pass wakes it — under the
   root's parallel limit, splices the stored background into the
   executor's first request only, runs the read-only conversation in the
   task's own documents, and settles the record; the usage books to the
   root ledger stamped with the task and run ids.
5. A wait on the user surfaces where the task is: a pending gate or a
   question shows in the tab's controls strip and counts on the list row
   and the header badge. A question becomes actionable only once the row
   parks on that exact card id, closing the transcript-first race. The
   verdict names the task (and the run, the
   card); the engine refuses one meant for another; the answer reaches the
   task's inbox, never the root chat.
6. The user coordinates from the list: locate without focus, archive a
   stopped discussion and find it again, read the counts and spend, step
   the parallel limit. Further sends go through `send`; a stop and a
   continue run through the lifecycle. Every command re-checks root
   ownership and the target revision first.
7. A conclusion worth handing back is edited in the share sheet and sent
   as one ordinary message through `SendChatMessage` — queued when free,
   a read-only busy-time reply while busy — the payload only.
8. When the user's own message asks for the work to be done, the
   discussion's run calls `request_development` citing that message: the
   record flips and is published, the development run queues behind it,
   and its writes land through the write guard behind the permission gate.
   It finishes on `PendingCheck`. The user can accept it or send it back.
   A new send moves the task to `Reworking` before the driver takes the
   note. Replaying the same request returns its receipt without starting
   another pass.
9. The watches ride along: the task list re-snapshots on collection,
   transcript, or conflict-ledger changes; a task's messages diff per
   subscriber over the merged (prefix + own) view. Dropping either
   subscription cancels nothing that runs.
10. An ordinary main-chat send goes through `SendChatMessage`: when the
   main channel is free it is queued as before, and when a main Turn is
   preparing/running or work is queued it starts an independent, read-only
   busy reply beside the Turn. It mounts `list_tasks` alone; new or changed
   work must take the explicit queue path so the serialized main Turn is
   its only mutator. Running replies are keyed by root and record ID.
   On first open, an unfinished reply becomes an interrupted failure
   before the first watch frame, so the user can retry it and later records
   can be consumed. The exchange is written to the root timeline. If the
   main work settles with unconsumed records a follow-up main request
   absorbs them at its next complete boundary. The internal prompt goes
   to the model only. A paused queue shows a localized, non-editable
   follow-up label. A system entry with no parts preserves the Turn’s
   change card and rewind timestamp, including on recovery, without changing the
   user’s message preview, title or model options. Task reports (and overall
   checks) are published to the same timeline and read by id, while the
   UI splices them into the main transcript without disturbing the live
   row.
11. A managed task that finishes with evidence enters review; the verdict,
   report, timeline row and rework input commit together under the judged
   revision/run/evidence digest, while failed/stale/forged verdicts defer
   visibly to the user check. On demand, an overall check freezes the
   managed task set and reports each item's verified, running, stale, or
   missing-evidence state.

## Constraints, state, and failure behavior

- **Error kinds a client can branch on**: `staleTask` (expired
  `targetRevision`) rides the wire as a code; `UnsupportedAction` stays a
  reserved wire code with no remaining orchestration action; a missing
  requestId, a parallel limit outside 1–8, and an empty share body are
  bad-params failures. Storage failures, unknown roots or tasks,
  unconfigured providers, unverified legacy records, a source chat with
  nothing to inherit, a source task that is not this root's, holds no
  conversation yet, or cannot be replayed, a worktree that could not be
  prepared, a refused development request, and a ruling on a decided,
  retired, or foreign conflict surface as plain failures carrying the
  engine's own message.
- **One task per continued document**: the store's `(rootChatId, legacyDocId)`
  index is unique; concurrent first creates race it and the loser returns
  the winner's task like a repeat query. A side chat and a task-source
  peer are fresh tasks by construction: the per-requestId creation lock
  and the receipt keep one request from minting two, and only a replayed
  requestId returns the task its first attempt minted. A retry of any
  send replays its receipt instead of sending the message twice.
- **A task source is lineage, and snapshots do not nest**: the new task
  inherits the source's own conversation alone — never the background the
  source itself inherited — with one card naming what the source published
  at the cut. It gets its own id, its own cancel token, and no dependency:
  a stop of the source reaches nothing of it, and the source's later turns
  are not copied — what each turn knows of the source is one standing read
  at the turn's start (its phase or wait, and whether the main chat is in a
  Turn), stated in the prompt and never pushed. Only the user's choice
  shares an independent discussion;
  a model cannot read one at all, since a task is no Chat for `read_chat`.
  A running source is read under its own run's persistence lock, so the
  cut is consistent whatever the source is doing.
- **A dependency is a scheduling fact, and its wake is one-shot**: the
  edges are judged at admission and on each pass wake, always from the
  prerequisites' latest records — no remembered version, so a revised
  prerequisite blocks again. A parked dependent holds no slot, an
  unrelated task's admission never waits behind it, and a prerequisite's
  failure or stop cancels nothing. The wake is edge-triggered on the
  queued prerequisite wait alone: after the dependent proceeds — or if
  the user stopped it, or the process restarted — a later pass of the
  same prerequisite restarts nothing, and only the next admission (a
  send, or a fresh park) judges the records again.
- **Eligibility is engine-verified**: a submitted role mints nothing; scripted,
  structured, running, cross-root, and unprovable records stay read-only. A
  fresh continuation is verified at send — a continuable entry for an
  unbound document is an offer, not a grant. An already-bound entry stands
  on the index even if the record was pruned since (the index gates
  creation only, like a repeat query).
- **Every verdict names its target**: a task's waits are keyed to its task
  and run, the UI sends the ids it rendered, and the engine checks them
  before consuming anything. A stop retires the open cards; nothing is
  replayed after a restart.
- **Development opens on the user's word alone**: the request must cite the
  user message that opened the run, the record flips before the run is
  queued (a queued run that fails to open leaves a managed record the user
  can continue), and the asking run never counts as the managed work. The
  investigation ceiling of a continued record is fixed.
- **Dispatch stays on ordinary main Turns and honors user sovereignty**:
  the dispatch surface (`list_tasks`, `create_task`, `supplement_task`,
  `adjust_task`, `stop_task`) mounts ONLY when `mounts` confirms an
  ordinary main Turn (and `PreviewChatContext` uses the exact same predicate),
  withholding it from `/workflow`, workflow reports, Plan Mode, Provider
  Mode, Goal continuations, Routine runs, subagent children, and task runs.
  Merely mentioning `Workflow` or quoting legacy workflow marker text never
  mounts `Workflow` or drops dispatch. All mutating dispatch calls dedupe by
  persisted `(request_id, action)` `ToolReceiptRecord` entries in `state.json`
  and check `managed` plus `targetRevision`, so stale model arrangements
  after a user edit or stop fail honestly and a direct user stop always wins
  (delivered late supplements queue turns the driver drops until explicit
  continue). Unmanaged discussions stay hidden in `list_tasks`, `create_task`,
  and conflict views; unconfirmed overlapping edits surface diffs for user
  escalation (`ask_user`) instead of silent overwrite. A busy reply mounts
  `list_tasks` alone: it cannot repeat an in-flight dispatch from its safe
  snapshot, and work that must change tasks takes the explicit main queue.
- **Main-chat sends choose one destination per requestId**: the route
  record is durable before the queue receive, so retries, lost receipts,
  and restarts replay the chosen path — busy never queues or steers, and
  storage/rewind/pause rules stay on the old queue path. Background tasks
  are not main-channel work; the existing `QueueCommand` paths
  (explicit queue, old clients, Steer, attended sends) are unchanged.
- **Watches are read-only and disposable**: reconnecting opens with the
  latest state (the list's full snapshot, the messages' reset), the frames
  carry the shared transcript contract's stable ids, and a dropped
  subscription never cancels a run — commands are unary and already
  accepted.
- **The message watch polls what the run writes**: a task's run loads its
  documents per turn, so no in-memory watch is shared with it; the stream
  re-reads the transcript document on fs events over the task's directory
  with a poll backstop, and diffs per subscriber. The frame-size fallback of
  the shared differ applies unchanged.

## Verification

```sh
cargo test -p holt-engine --test all orchestration
cargo test -p holt-engine --test all orchestration_dispatch
cargo test -p holt-engine --test all orchestration_busy_reply
cargo test -p holt-engine --test all orchestration_main_history
cargo test -p holt-engine --test all orchestration_timeline_ui
cargo test -p holt-engine --test all orchestration_review
cargo test -p holt-engine --test all orchestration_rework
cargo test -p holt-engine --test all orchestration_reports
cargo test -p holt-engine --test all orchestration_overall
cargo test -p holt-engine --test all orchestration_scenario
cargo test -p holt-engine --test all workflow_rpc
cargo test -p holt-engine --lib orchestration
cargo test -p holt-engine --lib orchestration_review_input
cargo test -p holt-engine --lib orchestration_send_routing
cargo test -p holt-engine --test all message_queue_rpc
cargo test -p holt-engine --test all queue_commands_rpc
cargo test -p holt-engine --test all repo_contracts
cargo test -p holt-rpc
cargo test -p holt-ui orchestration
cargo test -p holt-ui approval_bar
cargo check -p holt-runner
```

Dispatch: an ordinary main Turn mounts all six dispatch tools (including `request_overall_check`, matching
`PreviewChatContext` when quoting `Workflow` markers) while excluding Plan
Mode, Provider Mode, and explicit `/workflow` runs (unit tests additionally pin
workflow reports, Goal continuations, Routine runs, and compaction); a
dispatched task inherits `managed = true`, `MainAgent` creator, and
`Development` access without dispatch or `Workflow` tools; a peer cut from a
managed task with `dependsOn` inherits the source's constraint and stays parked
while the source reworks on `PendingCheck` before waking on `acceptCheck`;
`list_tasks` excludes independent discussions while surfacing managed
touched files and real two-task overlapping conflict diffs (which the main
agent escalates via `ask_user` without overwriting on disk); `adjust_task`
bumps revision, resets attempts, voids old reviews, re-queues `PendingCheck`
to run under the revised prompt, and refuses stale revisions; persisted
`(request_id, action)` receipts dedupe replays and allow distinct actions per
id while refusing altered arguments; and a direct user stop keeps the task at
`Stopped` (refusing late model supplements until explicit user `continue`).

Dependencies: C parks naming its first unmet prerequisite with no slot
held and no model request; a pass through the real `acceptCheck`
dispatch wakes it, the reason re-targets as each prerequisite passes,
and only the last one admits C; a republished prerequisite and a
stopped source restart nothing; a failed prerequisite names its reason
while unrelated work completes; a stop or the quit path's driver
teardown leaves the wait standing and a later pass revives nothing;
the store refuses cross-root, invisible, repeated, and cyclic edges
and blocks a frame carrying an edge the writer could not have
committed.

The RPC suites drive real Turns through the scripted provider. Root source:
a side chat inherits the context and runs in the root's directory in a
project, without a project, and in a session worktree prepared once for
the side chat and the main Turn; one opens while a main tool waits; the
three refusals name their own reason. Task list: the list keeps changing
after the last message watch closes; a reconnected first frame counts the
cursor, not its own events; an archived task hides and comes back; the
limit defaults, bounds, and belongs to its root; lowering it never kills a
running task. Share: only the confirmed conclusion reaches the main model
(a marker planted in the discussion stays out of it), a live Turn routes
it to an independent reply, a retry never sends twice and a changed body is refused.
Task source: a running source's findings reach the new task while its open
call rides as a state note and is never replayed, and the new task
outlives the source's stop; the model cannot read a discussion by id (the
main chat's and another task's `read_chat` answer "not found") while the
user's own choice shares it, with no nested snapshot and nothing in the
chat or Session lists; each turn's prompt states the source's standing as
that turn finds it while the source's later conversation never reaches the
new task; cross-root and forged sources refuse before
anything is read; a retried create returns the same task and only a fresh
request mints another peer; an unreadable source names its record; the
peer runs in a No Project chat's own folder and in a session worktree.
Gates: answering one of two identical questions wakes only that task; a
stopped task takes no answer; a question wait frees the slot and the
answer takes one again; a denied write changes nothing and an allowed one
lands; a stopped or restarted task keeps no approval. Development: a
discussion's material cannot start development; a direct request and a
discussion on the user's word each open managed development, with and
without a project, and an old investigation keeps its ceiling; two
development tasks share one workspace; a rewind after a task wrote is
refused whole. The UI suites mount the full Shell over scripted streams:
the button and the command open isolated drafts and a failed first send
retries under the same request id; the list and its badge outlive the last
tab and a row locates without taking the focus; the share sheet sends only
the edited text and cancel sends nothing; the reopened pane still shows
the first task's approval, keys and mouse reach the named target, a late
reply changes nothing on the item shown now, and a refusal keeps the note
with its reason in both languages; with the pane closed one task finishes
while another waits for its approval; the entry on a running or a finished
tab and a list row each open a peer draft that names its source and states
its scope without sending, the first send names the source task and the
reply's notices show, a refused send keeps the draft and retries under the
same request id, follow-ups and stops reach each task alone, a draft stays
on its root across selection changes, and a vanished source keeps the
draft and closes the send.

Busy reply and timeline: with the main tool behind an approval and every background slot held, `SendChatMessage` still returns a grounded busy-time answer before anything is released, and its exact tool surface is `list_tasks` alone — even a scripted attempt to repeat the in-flight creates mints nothing. Forged Workflow authorization is refused, duplicate requests make no second model call, and a failed reply retries under its original requestId; progress and other read-only records absorb in intake order at the next round boundary with no task mutation and one consumption across compaction/reopen; list frames carry timeline metadata only, `GetTaskReport` reads bodies by id, cross-root ids refuse, and private discussion text never enters the frame; the UI splices two busy exchanges beside a streaming main row, replaces late completions by id, preserves rows on reopen, retries a failed busy record with its attachments/options, opens/rechecks the report's task, and leaves plain chat rows unchanged. Composer: Enter sends `SendChatMessage`, Cmd-Enter steers only a live Turn, Alt-Enter and the live Queue button take the explicit old queue path, the landed destination is shown, only `UnknownMethod` falls back to `QueueCommand` with the same identity, retries keep requestId/options/attachments, and specialized modes, skill mentions, `/workflow`, and new-chat first sends keep the original queue path. Review/rework/reports/overall/scenario: suspended review answers progress and discards a stale verdict after a file edit; forged/empty verdicts and missing/failed evidence cannot pass; two automatic reworks reuse the same task and pause; stop cancels late approval/rework and continue wakes dependents; recheck updates the same stable report/timeline row; B reports while A still reworks and A reports passing only after its fix; reconnect/reopen yields one report/index row and usage equal to unique ledger records; overall check distinguishes verified/running/stale/missing and excludes discussions while the tool, RPC, and progress share the frozen service; the Project and No Project scenarios run request → dispatch → rework → reports → overall → restart with no duplicate execution, charge, or notification.
