# Holt Domain Glossary

What each term means, and which words not to use for it (`_Avoid_`). A term
earns an entry when two readers could name the same thing differently, or
one word could mean two things. How a term behaves lives on its
[subsystem page](docs/subsystems/README.md); why it is that way lives in
[DECISION.md](docs/DECISION.md), cited as `ADR-<slug>`.

## Spaces and chats

- **Space**: a (device, folder) pair — the unit of organization in the sidebar. A space's folder may or may not be a git work tree.
- **Home space**: the engine-owned default space every project-less chat belongs to (ADR-home-space-for-project-less-chats). Always present, never renamed or deleted, never listed among projects — its seat in the project picker is the "No project" row, wearing a dashed folder glyph instead of a project's folder. Each chat in the Home space works in its own folder, `<data dir>/workspace/<chatId>`, created with the chat — Holt's own scratch ground under the data dir, never the user's real home. The space's own folder (`workspace/default`) belongs to chats minted before per-chat folders existed.
  _Avoid_: no-project chat, spaceless chat, default workspace
- **Working directory** (of a chat): the folder each of the chat's Turns runs in — the space's folder, or the chat's own folder under `workspace/` for a chat without a project. It is fixed when the chat is created and never moves during the chat's life; only the branch inside it switches. A Turn always runs on whatever the working directory holds when the Turn starts. Exception: a session-worktree chat (ADR-session-worktrees-are-chat-owned-isolation) re-parents to its worktree Space at first admission, and the worktree folder becomes its working directory from then on.
  _Avoid_: refs fixed at creation, locked session refs (a chat's working directory and branch are switchable at any time)
- **Chat link**: a `holt://` reference to one Chat in a specific Workspace. Its opaque Workspace locator prevents the link from resolving against a different local or synced Workspace.
  _Avoid_: conversation link, session link
- **External application opener**: the titlebar control that opens the current Chat's Working directory in a user-selected local application. The device remembers the selection and defaults to Zed when available.
- **Chat manager**: the global page listing every Chat on the device — active and archived, across all Spaces — with text search, status and Space filters, and multi-selection for batch operations. Batch delete is irreversible and confirmed once with a breakdown (Spaces involved, session-worktree chats, chats with a live Turn); batch archive and unarchive are reversible and unconfirmed. The selection is a persistent set that survives filter changes; Select all covers the currently filtered list. A row click toggles the row in the selection (shift-click extends a range); opening a chat is a double click or the row's Open action, and archived chats never open.
  _Avoid_: thread manager, session manager (the managed entity is the Chat)
- **Pinned** (a chat): a chat held in the sidebar's pinned section above the sorted Sessions list. The mark belongs to the chat itself — it travels with the chat's record, not with a device — and Unpin is its only inverse. Pinning changes placement only; it gates nothing.
  _Avoid_: star, favorite
- **Title source**: whether a chat title was supplied by the user or produced automatically; a user-supplied title is authoritative over later automatic suggestions.
- **Automatic title**: a short, model-generated name derived from a chat's first user prompt, used only when the chat has no user-supplied title.
- **Title settings**: the device-wide choice of model and instruction used for automatic titles; an empty model means automatic titles are disabled.
- **Title task**: the one-shot background operation that asks the configured model for an automatic title after a chat receives its first user prompt; it is independent of the Turn lifecycle and never becomes chat History.

## Engine streams

- **Watch**: a live engine stream that keeps one UI snapshot current.
- **Watch coordinator**: the internal module that owns watch subscription, frame decoding, retry, and cancellation policy.

## Queue and Turns

- **Turn**: one agent run of a chat — starts when its queued command begins running, ends when the run finishes or is interrupted.
- **Pending message**: a user message accepted for later execution in its chat; skill invocations ride inside one as mentions. Each pending message starts its own Turn when its turn to run arrives.
- **Message queue**: a chat's ordered collection of pending messages and manual Compaction commands; ordinary sends join its tail. Pending items survive an app restart, after which execution is paused until the user explicitly continues the queue.
- **Paused queue**: a message queue whose pending items do not start automatically; an Attended send is the one exception and is admitted at once. Continue resumes automatic execution and lifts any single-message restriction; Run now executes a selected message while leaving the rest paused. When the queue settles with no pending items, nothing executing, and no queue-level error, the pause is cleared.
- **Attended send**: a message the user submits while nothing executes in its chat. Even a paused queue admits it immediately, ahead of parked items, and it runs alone: it neither waits behind parked work nor resumes it, and when it settles the queue is as paused as before. A submission that arrives while work is executing is an ordinary pending item.
  _Avoid_: direct send (nothing bypasses the queue)
- **Steer**: an explicit request to interrupt current work and prioritize a pending message for a new Turn after that work has ended. Multiple Steer requests awaiting execution keep their submission order ahead of ordinary pending items; an interrupted Turn stays in the record and is not automatically retried.
- **Interrupt confirmation**: the two-press protocol for interrupting a live Turn from the keyboard: the first press arms a pending interrupt, and a second press within a short window confirms it. An armed confirmation lapses when the window passes, the Turn ends, or the chat changes; while armed the button reads ESC in its usual circle form. Guards against accidental interrupts; the mouse stop control stays immediate.
  _Avoid_: double-Esc stop
- **Last-message edit**: a revision of the latest user message already in a Chat's Transcript, replacing that message and its subsequent conversation with a new Turn. Drafting the revision leaves an active Turn running; submitting it requests the replacement.

## Transcript and History

- **Transcript**: the scrollable rendered history of a chat — user messages, agent output, and tool rows in order. Compaction never removes rows from it; a Last-message edit replaces the latest user message and removes the subsequent conversation. It is anchored document-style: rows lay out from the top of the pane, and a short transcript leaves empty space below rather than rising from the bottom.
- **History**: an agent's model-facing message sequence — what it sends to the model as prior conversation. A chat and each of its Subagents have separate Histories. Persisted alongside the Transcript, but a separate record: Compaction shrinks the History, never the Transcript.
  _Avoid_: context, conversation, memory (for the model-facing message sequence — it is the History)
- **Compaction**: replacing the older part of an agent's History with a model-written summary while keeping a recent tail verbatim. Triggered automatically when the History approaches the model's context window, or when the provider rejects a request as too long (the Turn then continues); a chat also supports manual `/compact`. Marked in the Transcript by a divider whose summary can be expanded.
  _Avoid_: summarization, truncation, pruning (for shrinking the History — it is Compaction)
- **Pinned** (a transcript): the state in which the viewport follows the tail as new rows stream in. Scrolling up releases the pin; scrolling back near the tail re-engages it.
- **Saved viewport**: a chat's remembered scroll position, restored when the chat is reopened. A chat with no saved viewport opens at its latest content.

## Composer input

- **Slash command**: a composer directive starting with `/` that the UI intercepts and handles itself — sent as a typed command (`/compact`), answered locally (`/plan`), or rewritten to a bundled prompt (`/init`, project spaces only — the Home space offers it neither in the menu nor by typing); the raw directive never reaches the model. Skills are not a directive — they are inline mentions (see Skill mention).
- **Path reference**: a file or folder location attached to a user message for the agent to consult. It refers to whatever exists at that location when the agent reads it, including a missing target; it does not preserve a snapshot of the contents.
- **Managed image**: a local image owned by Holt, created from pasted image content that has no source file path. After submission it is retained with its chat so a Path reference can still preview or read it after restart.

## Skills

- **Skill**: an instruction bundle in the Agents Skills format — a directory holding `SKILL.md` (YAML frontmatter with `name` and `description`) plus optional resources — that extends the agent's behavior. Holt references skills where they live; it never copies, moves, or registers them. A skill becomes available by being placed in a skill root — that is the only way in.
  _Avoid_: importing or registering a skill (placement in a skill root is the only way in)
- **Skill root**: a directory holt scans for skills. Three, in precedence order when names collide: **project** (`.agents/skills` at the chat's working directory) > **personal** (`~/.agents/skills`) > **holt** (`~/.holt/skills`). The nearest root wins; shadowed and invalid skills surface only in Settings, never in the composer's skill menu.
- **Skill listing**: the model-visible advertisement of available skills — name, description, and location only, never content. Skills marked `disable-model-invocation` are excluded from it but stay manually invocable.
- **Skill mention**: a `$name` token or a linked `[$name](SKILL.md path)` reference written inline in a user message. Resolution is path-first — the linked form invokes exactly the file it points at, even a shadowed one — falling back to the name; an unresolved mention stays ordinary text. The `/` menu inserts the linked form as a `$name` chip.
  _Avoid_: slash invocation, `/skill` command
- **Skill invocation**: handing a skill's full content to the agent. The model does it itself by reading the skill file once the listing matches its task; the user forces it with a Skill mention inline in an ordinary message, and the engine prepends the skill's formatted block to that Turn's prompt.

## Git and change sets

- **Checkout**: the canonical identity of one working copy of a git work tree, `sha256(deviceId ‖ NUL ‖ git_dir)`. Diffs are grouped per checkout, not per folder path.
- **Branch switch**: moving a working directory's HEAD to another ref (a safe `git switch` — it never discards, merges, or stashes). A switch may happen while a Turn is live: the Turn is not interrupted, and the next Turn runs on whatever the working directory holds at its start. A ref already checked out in another worktree cannot be switched to — that worktree is reached by importing it as a Space, never by pointing a chat at it.
- **Worktree**: a linked git work tree. It is a Space-level concept: a worktree joins holt by being imported as its own Space, and chats under it switch branches inside it like any other working directory. The one automatic import is the session worktree (ADR-session-worktrees-are-chat-owned-isolation): a chat created with the "New worktree" checkout kind binds an isolation intent at send acceptance, and the engine materializes `<data dir>/worktrees/<chat id>` on a fresh `holt/<chat id>` branch at first admission — reusing an existing, correctly-registered worktree as-is — registers it as its own Space, and moves the chat there. A failed materialization fails the message visibly and never falls back to the main checkout.
- **Source context**: the repository identity a chat's Turn is stamped with when it starts — repo root, branch, checkout id. It is the only branch metadata trusted for identity; the chat's scalar branch field just echoes the most recent Turn's stamp.
- **Diff scope**: which comparison a Changes pane shows. Four flavors: **working tree** (uncommitted changes vs HEAD), **branch** (everything the branch adds over the merge-base with a base ref, working tree included), **latest turn** (net changes since the chat's last turn started), **history** (the commit graph); a fifth, **commit**, exists only as a pinned per-commit pane.
- **Base ref**: the branch a branch diff is taken against; defaults to the repo's default branch.
- **Turn diff**: the net working-tree changes since the chat's last turn started. Pre-existing uncommitted changes are not part of a turn unless the turn touched them.
  _Avoid_: agent diff, session diff
- **Turn baseline**: the working-tree state captured immediately after a Turn is admitted and before its execution begins. It defines the comparison boundary for that Turn's change set.
- **Turn change set**: the net file changes produced between a Turn baseline and its current or final working-tree state. It belongs to the parent main-chat Turn; subagent edits are included in the parent's set.
- **File change**: one added, modified, deleted, or rename-detected path within a Turn change set, with Git-derived line counts where applicable.
- **Review**: a read-only view of a Turn change set's per-file diff in the right sidebar.
- **Open**: opening the current post-Turn file in the right sidebar; deleted files remain reviewable through their diff.
- **Git panel**: the right-pane panel for a working directory's uncommitted git state. It lists changed files in three read-only sections — Staged, Unstaged, Untracked — and its History tab shows the commit graph. The Changes diff viewer stays a separate surface.
  _Avoid_: calling the status list "Changes" (Changes is the Diff scope viewer)
- **Staging**: git's index, as the Git panel displays it. Staged holds the index's current contents; Unstaged holds what the worktree still owes it. A path can carry both at once and appears in both sections. Holt only displays this state — staging, unstaging, and committing happen outside the panel. Ignored paths never appear.
  _Avoid_: tracked (the middle section is Unstaged)

## Files and search

- **File sidebar**: the file tree rooted at the current Chat's Working directory, shown to the right of the file contents area. It follows the selected Chat's directory and can be hidden independently of the contents area.
- **File editing state**: a Space's open file tabs, unsaved file contents, and file-tree expansion state, shared by all Chats in that Space.
- **Content search**: regex search over file contents, rooted at the chat's working directory by default and scoped by a path prefix and a filename filter. Relative paths resolve against that directory; absolute paths may select another search root. The agent-facing tool is named `grep`; the transcript renders it as a Search chip. Hidden files are searched; ignored files are not.
  _Avoid_: grep tool, agent search

## Web tools

- **Web fetch**: the agent-facing retrieval of one web URL over http(s), returned as readable content within the tool's size limits. It reads pages; finding them is Web search's job.
  _Avoid_: fetch (that is git vocabulary), browse
- **Web search**: the agent-facing query for web results — a list of titles, URLs, and snippets from the configured Search backend. It finds pages; Web fetch reads them.
  _Avoid_: search on its own (Content search is the local one)
- **Search backend**: the external search service Web search queries — one of the built-in vendors (keyless Exa by default, or one carrying the user's own key) or a custom one the user defines in `search-backends.json` — chosen in Settings. Several may be configured; at most one is active. When none is active, the Web search tool is absent from the model's toolset — never an error.
  _Avoid_: search provider (a Provider is a model provider)

## Providers and models

- **Provider**: a source of models a chat can run, addressed by id and carrying its auth shape and transport. A Provider is either built into the compiled catalog or user-defined.
  _Avoid_: vendor (one vendor may expose several Providers — minimax and minimax-cn are two)
- **Provider catalog**: the single merged set of providers and models that listing, resolution, and requests answer from — compiled entries underneath hand-edited overlay entries underneath live user entries. The compiled base is immutable; that immutability is what Provider reset relies on.
- **Custom provider**: a Provider the user defined — its own baseUrl, default dialect, and models — never part of the compiled catalog. Its key is entered through Settings-owned key entry, never as chat text.
  _Avoid_: user-defined provider, self-hosted provider, gateway
- **Custom model**: a model the user added beyond the compiled catalog, in one of two forms: a bare model ID whose metadata is borrowed from a template, or a Model record carrying first-class metadata.
- **Model record**: a complete model entry — dialect, baseUrl, modalities, context window, cost, thinking levels — that takes effect live. A record whose id matches a catalog model replaces that model outright.
  _Avoid_: model config, catalog entry
- **Hidden model**: a catalog model the user excluded from model listings; chats already configured with it keep resolving it. Reversible by unhide or Provider reset.
  _Avoid_: retired model, deleted model (nothing is deleted)
- **Model proposal**: an exact catalog change the engine has prepared and stored — model records, a custom provider, or hidden models — shown as a card in the Provider Mode transcript and applied only by its Write button, exactly as stored. A newer proposal touching the same provider supersedes it.
  _Avoid_: plan (Plan Mode vocabulary), diff, suggestion
- **Key request**: Provider Mode's way of collecting a provider API key mid-workflow: the assistant asks for it, a card in the transcript collects the value locally, and saving it notifies the chat to continue. The value never enters History, a tool argument, or the Transcript. The card shows the destination the key would be sent to, and saving it approves that destination for the chat. The provider may still be a draft that no proposal has written.
  _Avoid_: key prompt, password dialog, secret input
- **Provider reset**: dropping every user-written catalog entry for one Provider — model records, custom provider definition, hidden models — leaving the compiled catalog under the hand-edited overlay. Credentials are not catalog entries and survive it.
  _Avoid_: restore, backup, factory reset

## Permissions

- **Permission mode**: the per-chat standing policy that stands between a Turn's mutating tool calls and execution — which gatekeeper judges each one: the user (confirm changes), a model review pass (auto-review), or none (full access). Reads are never gated. New chats inherit the last mode used on the device.
  _Avoid_: sandbox (nothing is OS-sandboxed), trust level, ACL
- **Approval**: a mutating tool call paused for the user's verdict in confirm-changes mode — allow once, always-allow, deny, or deny with a written note (the note becomes the reason the model sees). Rendered as an approval chip in the Transcript that settles to its verdict.
  _Avoid_: permission prompt, confirm dialog (for Approval)
- **Auto-review**: the model pass that judges each mutating tool call before execution in auto-review mode — same model as the chat; a rejection blocks the call and returns the reason to the agent. Rendered as review chips in the Transcript.
  _Avoid_: auto-approve (Auto-review can reject)
- **Always-allow**: a chat-scoped, in-memory grant that passes matching mutating calls through the gate for the rest of the app session — bash matches by command prefix, write/edit by exact file path. Checked before the gatekeeper, so it holds across mode switches; cleared on restart and never persisted.

## Modes

- **Plan Mode**: a chat state in which the agent may inspect and reason about the workspace, then submit a plan for approval before implementation; it is independent of the chat's Permission mode. Entered with `/plan`; `/plan off` — or the chat-state card's off button — leaves it.
  _Avoid_: planning permission mode, read-only permission mode
- **Plan**: the Markdown of one proposed implementation plan — submitted through the `submit_plan` tool (a legacy `<proposed_plan>` text block still folds into a card).
  _Avoid_: todo list, task list
- **Plan submission**: the `submit_plan` tool call that hands a complete plan to the approval card as typed data.
  _Avoid_: plan text, plan output
- **Approval card**: the transcript card a plan submission lands; the user approves, rejects with feedback, or leaves it pending.
  _Avoid_: current todo
- **Provider Mode**: a chat-level mode, like Plan Mode and exclusive with it, under which the conversation adds and updates providers. Its Turns run a fixed catalog workflow with a toolset that touches no files; writes happen only through a proposal card's Write button, never by the agent. Entered with `/provider` or Settings' "Add with AI"; `/provider off` — or the chat-state card's off button — leaves it. It stays on until the user leaves it.
  _Avoid_: setup chat, setup session, wizard chat
- **Goal Mode**: a chat-scoped durable objective the agent loops on (ADR-goal-mode-verified-loop-at-turn-settle): after each settled Turn an independent verifier pass judges the goal from concrete evidence (files changed, tool results) and the engine queues the next step itself — a visible, deletable queue row. Set with `/goal <objective>`, controlled with `/goal off | pause | resume` or the chat-state card's pause/clear buttons. It is not a mode in the Plan Mode sense: no tool gating, no system-prompt change. Mutually exclusive with Plan Mode, Provider Mode, and routine runs.
  _Avoid_: goal as a permission/mode concept, loop mode, autopilot

## Subagents

- **Subagent**: an agent delegated a bounded task by a parent agent, with its own History. It receives a Task brief and applicable project instructions, and returns a final summary to its waiting parent; several Subagents may work in parallel.
- **Task brief**: the goal, necessary background, and acceptance criteria a parent agent supplies to a Subagent. It does not include the parent's entire History.
- **Explorer**: a Subagent that investigates and reports findings using only reading, Content search, another Chat's Transcript, and the web tools; it cannot change files or execute commands.
- **Worker**: a Subagent that can change files and execute commands under its parent Turn's Permission mode.
- **Workflow**: a script a main-chat agent writes to orchestrate many Subagents in the background; it returns at once, and its return value comes back later as a Workflow report.
- **Workflow run**: one execution of a Workflow, identified by the tool call that launched it; it can be stopped, and relaunched with `resume` to reuse the Subagents that already finished.
- **Workflow report**: the engine-queued Turn that hands a finished Workflow run's value (or failure) back to its Chat.
  _Avoid_: workflow message, callback

## Tasks

- **Task**: one piece of work under a main Chat, with one stable identity — a continued Subagent call, a Side chat, or a task opened from another task — that runs in its own documents with its own History and never joins the Chat list. It carries an objective and acceptance criteria, a phase, and a ceiling: investigation (read-only) or development.
  _Avoid_: session, fork, child chat (Chat and Subagent vocabulary); "task" for a Subagent call, a Title task, or a Routine run
- **Side chat**: a Task the user opens from a main Chat to discuss its context on their own, while the main Chat keeps working. It inherits a snapshot of the main Chat's context, runs in the main Chat's Working directory, and starts read-only and unmanaged.
  _Avoid_: fork, branch chat, thread
- **Task source**: the Task a new Task was opened from — the "new task from this one" entry on a task's tab or on its row in the task list. Lineage only: the new Task inherits the source's own conversation as it stands at its first message (never what the source itself inherited), becomes the source's peer under its own id, and is reached by nothing that happens to the source, a stop included. The user may pick any task of the main Chat as a source; the main agent only a managed one.
  _Avoid_: fork, branch, child task, nested chat (Chat and Subagent vocabulary)
- **Managed development**: a Task whose implementation the user has opened on their own instruction, in the same conversation as the discussion. Its record carries the objective and acceptance criteria, its run mounts the write and command tools behind the Permission mode, and its finished work waits for the user's check.
  _Avoid_: dev mode, worker task
- **Write conflict**: two requirements on the same lines of one file. The later write is refused, recorded with both sides, and parked until the user rules; re-reading the file does not clear it.
  _Avoid_: merge conflict (Git's), race

## Routines

- **Routine**: a user-defined prompt that runs on a schedule. It fixes the Space, model, Permission mode, and checkout kind its runs use; its schedule is a cron expression, or a single date and time for a one-time Routine, in a stated time zone. A one-time Routine fires once and is then done. Skills ride inside the prompt as Skill mentions. A paused Routine does not fire, and resuming does not make up the fires it passed. A Routine whose Space is removed pauses itself and says why; it resumes only after it is pointed at another Space. Editing changes only future runs; deleting a Routine leaves its runs as ordinary Chats. The sidebar presents Routines under "Scheduled".
  _Avoid_: scheduled task, job, automation (task is Task brief vocabulary)
- **Routine run**: one firing of a Routine — a new Chat, titled with the Routine's name, whose first message is the Routine's prompt. Runs are independent: none sees another run's History. Routines fire only while Holt is running (with or without a window); a fire that arrives while the Routine's previous run is still live — including one waiting on an Approval or a question — is skipped and recorded as skipped. Run now fires a Routine by hand under the same rule. The run's first message carries a caption naming its Routine (and marking a Catch-up run); in the sidebar list, a Routine's runs fold into its latest one.
- **Run outcome**: the recorded result of a Routine run, taken from its first Turn only — running, waiting (blocked on an Approval or a question), succeeded, failed, or interrupted; a skipped fire is recorded as skipped and has no Chat. Follow-up Turns in the run's Chat never change it.
- **Catch-up run**: the single Routine run that stands in for every fire a Routine missed while Holt was not running or the device slept, started at the next opportunity and marked as a catch-up.
  _Avoid_: backfill, replay (missed fires never run one-for-one)

## Background processes

- **Background process**: a long-running command an agent starts with `spawn_background`, detached from its Turn. It belongs to one Chat and does not survive an app restart (ADR-background-processes-carry-a-model-given-name-and-a-read-only-log).
  _Avoid_: job, task, daemon (those collide with Workflow and Title task)
- **Task name**: the short name the model gives a background process when it starts it. The UI identifies the process by that name. Names may repeat, so a status listing also carries the process id.
  _Avoid_: label, title (those are the Chat's title and the Title task)
- **Process log**: the read-only output of one background process, shown as a right-pane tab.
  _Avoid_: terminal, console (it cannot take input)

## Terminals

- **Terminal**: an interactive shell session operated directly by the user inside Holt, owned by one Chat or, on a new-chat canvas, by that Space's canvas. Switching chats or Spaces, or hiding its view, keeps it running. It is independent of the agent's bash tool calls and does not automatically contribute to History or Transcript.

## App updates

- **Managed install**: the install shape the engine can recognize and update in place — a macOS `.app` bundle, a Windows directory carrying `holt-release.marker` beside the exe, or the AppImage that `$APPIMAGE` names on Linux.

## Usage

- **Usage record**: the token measurements of one provider round-trip — input, output, and cache tokens — attributed to the Chat that caused it and stamped with its source (Turn work, Subagent, Compaction, Auto-review, Title task), provider, and model. Every model call a chat causes produces one; an interrupted Turn keeps whatever the provider reported.
  _Avoid_: cost, spend (token counts only — no prices)
- **Usage total**: a chat's running gross sum over its Usage records, all token fields included; the number the chat's usage ring and its hover card show. Consumers filter by source kind themselves.
- **Context occupancy**: how full the next model request would make the next model's context window — a live fraction from the latest provider report, shown against the model the chat would run next. Never persisted, and never a name for the History itself.
  _Avoid_: context usage, token usage (those are Usage records)
- **Usage overview**: the Settings page that aggregates every Usage record on the device — live chats' ledgers and the Usage archive, all source kinds — into ranged totals, per-model daily series, and a by-model/by-project breakdown; a project is a chat's Working directory.
  _Avoid_: usage dashboard, token stats page
- **Usage archive**: the device-level, grow-only stream that a deleted chat's Usage records are restamped into; per-chat ledger data dies with the chat, the archive survives it.
- **Cache hit rate**: the share of prompt tokens served from cache — cache reads over input plus cache reads; cache writes are excluded.
- **Metered round-trip**: one provider request together with the assistant message it produced — the unit of usage accounting; every LLM call a chat causes (Turn work, Subagents, Compaction, Auto-review, Titles) is one or more round-trips. Tool execution and idle time live between round-trips and belong to none of them.
  _Avoid_: request (ambiguous), API call

## MCP

- **MCP server**: an external tool provider Holt connects to as an MCP client over stdio or Streamable HTTP. Always written with the prefix; bare "server" stays reserved for the RPC backend.
  _Avoid_: plugin, extension, connector
- **MCP connection**: the engine-owned live link to one MCP server, shared by every chat on the device. A Turn snapshots the tools its connections offer when the Turn starts.
- **MCP tool**: a tool an MCP server exposes. The model and the permission rules know it only by its two-level name `mcp__<server>__<tool>` — never bare, never server-less.
  _Avoid_: remote tool, custom tool
- **Deferred MCP tool**: an MCP tool whose request carries only its catalog line — name and one-line description — because the model's provider keeps its schema out of the static tool list and no `mcp_tools` call has loaded it yet.
  _Avoid_: unloaded tool, pending tool
- **Loaded MCP tool**: an MCP tool whose request carries its full definition — handed over by an `mcp_tools` call, or present in the static tool list because the provider does not defer schemas.
  _Avoid_: active tool, enabled tool
- **Manual definition**: a user-written entry of `mcp.json`, kept apart from presets with its own filters and switch. Its tools carry no installation identity, so a session grant matches their full tool name alone.
  _Avoid_: custom server, legacy server, user MCP
- **MCP preset**: one of the services in the engine's compiled catalog, offered ready-made under Settings → MCP; its id is the name of the MCP server it becomes. A preset without an installation is listed under Discover. One with an installation stays under Installed whether it is disabled, expired or in name conflict, and connecting it again replaces its account instead of adding a second.
  _Avoid_: integration, connector, built-in server
- **Installation**: the saved record of a connected preset — its installation UUID, connection method, switch, disabled tool names and credential, together in `mcp-presets.json`. The UUID is the identity behind session grants and connection reuse: it survives a token refresh and a switch toggle, and changes when credentials are replaced or the preset is reinstalled. Installed means saved, not reachable; the tool count is the last successful test.
  _Avoid_: account, connection (that is the live link), configured preset

## `crates/doc` schemas

- **Workspace registry**: typed index of devices, spaces, chats, and session status rows.
- **Workspace registry adapter**: a storage-specific implementation of the workspace registry interface, such as Loro or HLC/overlay storage.
