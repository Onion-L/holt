# Holt — Architecture

A desktop-only UI shell. The frontend talks to a small in-process engine over a typed RPC contract; its first real capability is the `holt-core` agent loop. README.md covers the project overview and quick start.

This file owns topology, the hard boundaries, and the maps between them. How the system runs today lives in [docs/subsystems](docs/subsystems/README.md).

## Topology

```
gpui UI ── in-memory RPC (ndjson envelopes) ── LocalEngine + holt-core agent loop
```

One binary, headed only. The UI links `crates/engine` for exactly one thing — assembling the local backend at bootstrap (`EngineHandle::bootstrap` in `ui/state.rs`). No feature code in `crates/ui` calls backend logic: it talks the typed RPC contract in `crates/rpc` over an in-process duplex (`holt_rpc::memory_client`). The local backend implements the `RpcService` contract; a different backend can slot in behind the same trait.

## Crates

| Crate | Role |
| --- | --- |
| `apps/holt` | The binary: logging setup + `holt_ui::run_app`. No CLI. |
| `apps/holt-runner` | Headless Turn runner for the local eval harness; assembles `LocalEngine` in a fresh data dir and runs one full-access Turn through the RPC contract. Not packaged. |
| `crates/ui` | The whole gpui viewport. Agent-agnostic — it renders `MessagePart`s from `holt-doc`, never raw agent events. |
| `crates/engine` | The backend adapter: `LocalEngine` serves the RPC contract. Every subsystem page's "sources" rows live here. |
| `crates/rpc` | The typed control plane: framing, `RpcClient` (call/subscribe), `RpcService` dispatch, memory transport. Method names live in `rpc::methods` — the full UI↔backend surface. |
| `crates/proto` | Shared types: `ProviderId`, provider-qualified models and run configuration, entities (Chat/Space/Device/Session), view derivations, usage frames. |
| `crates/doc` | Wire types both ends exchange — `MessagePart`, `SessionMessageEntry`, `TranscriptFrame` — plus transcript-frame diffing. Persistence itself is engine-owned (see persistence). The crate's Loro session/workspace schemas and HLC registry port are dormant — nothing outside `crates/doc` links them. |
| `crates/theme`, `crates/syntax` | Theme library and syntax highlighting. |
| `crates/core` | The agent core (package `holt-core`, lib `holt_core`): provider adapters and streaming, the agent loop, the harness. Free of Holt domain concepts — `crates/engine` is the only adapter. MIT-licensed (decision: agent-core-is-a-holt-owned-workspace-crate). |

## Hard boundaries

Four fences every change must respect:

1. **UI ↔ backend goes only through `rpc::methods`.** The one exception is bootstrap assembly. Reply shapes are serialized camelCase; the UI parses tolerantly and skips methods that answer `UnknownMethod`.
2. **`crates/engine` is the only adapter of `crates/core`** — domain concepts never leak into the core.
3. **git2 access lives only in `engine::git`.** The UI never touches the user's repository or working files: every workspace path goes through the engine — the file sidebar's reads and saves through `engine::files`, the agent's mounted file tools through `engine::tools`.
4. **The engine owns the persisted records it serves; the UI owns its three local preference files** (listed under Data on disk). A whole file is replaced atomically; whether a missing or malformed file loads empty, adopts legacy rows, or fails loudly is a per-file policy that lives in the owning subsystem page.

## The RPC surface

Method names live in `rpc::methods` (code is the contract). Each family's behavior — parameters, failure modes, lifecycles — lives in its owning page:

| Family | Selected methods | Owning page |
| --- | --- | --- |
| Identity, entity watches, mutations, self-update | `EngineInfo`, `WatchChats`, `WatchSpaces`, `WatchSessions`, `Mutate createChat` (and the other registry ops), `UpdateStatus` | [shell-registry](docs/subsystems/shell-registry.md) |
| The run: queue, rewinds, terminal events, retries | `QueueCommand`, `ReorderQueuedMessage`, `RewindToMessage`, `ConfirmRewind`, `WatchMessageQueue`, `WatchTurnTerminalEvents`, `WatchTurnRetry`, `RetryTurnNow` | [conversation-policy](docs/subsystems/conversation-policy.md), [run-loop](docs/subsystems/run-loop.md) |
| Provider configuration and catalog writes | `ListProviders`, `SaveProviderKey`, `SaveModelRecord`, `ProbeProvider` | [provider-transport](docs/subsystems/provider-transport.md) |
| Permission modes, approvals, questions | `Mutate setChatPermissionMode`, `ResolveApproval`, `SettleQuestion` | [permission-gate](docs/subsystems/permission-gate.md), [conversation-policy](docs/subsystems/conversation-policy.md), [task-orchestration](docs/subsystems/task-orchestration.md) |
| Plan and Provider modes, proposals, key requests | `EnterPlanMode`, `ApplyModelProposal`, `SettleProviderKeyRequest` | [modes](docs/subsystems/modes.md) |
| Goals and routines | `CreateGoal`, `SetGoalPaused`, `ClearGoal`, `ListRoutines`, `RunRoutineNow` | [goals-routines](docs/subsystems/goals-routines.md) |
| Catalog: models, commands, skills | `ListModels`, `ListCommands`, `ListSkills`, `GetSkillSettings`, `SaveSkillSettings` | [prompts-skills](docs/subsystems/prompts-skills.md), [provider-transport](docs/subsystems/provider-transport.md) |
| Workspace files and images | `ListWorkspaceEntries`, `ReadWorkspaceFile`, `SaveWorkspaceFile`, `StageImage`, `SearchFiles` | [workspace-files](docs/subsystems/workspace-files.md), [write-coordination](docs/subsystems/write-coordination.md) |
| Git and Turn change sets | `ListRefs`, `GetCheckoutDiff`, `GetTurnChangeSet`, `RestoreTurnChanges` | [workspace-git](docs/subsystems/workspace-git.md), [write-coordination](docs/subsystems/write-coordination.md) |
| Terminals | `OpenTerminal`, `WriteTerminal`, `SubscribeTerminal`, `CloseTerminal` | [terminals](docs/subsystems/terminals.md) |
| Background processes | `ListBackgroundProcesses`, `WatchBackgroundProcesses`, `SubscribeBackgroundProcess`, `KillBackgroundProcess` | [background-processes](docs/subsystems/background-processes.md) |
| Transcript and subagent blobs | `WatchDocMessages`, `FetchToolBlob` | [persistence](docs/subsystems/persistence.md), [subagents](docs/subsystems/subagents.md) |
| Workflow runs | `StopWorkflow` | [workflows](docs/subsystems/workflows.md) |
| Task orchestration | `SendChatMessage`, `CreateChatTask`, `CommandChatTask`, `WatchChatTasks`, `WatchTaskMessages`, `GetTaskReport` | [task-orchestration](docs/subsystems/task-orchestration.md) |
| Usage | `WatchChatUsage`, `PreviewChatContext`, `UsageStats` | [persistence](docs/subsystems/persistence.md), [run-loop](docs/subsystems/run-loop.md) |
| MCP settings and connections | `GetMcpSettings`, `SaveMcpServer`, `ConnectMcpPreset`, `UpdateMcpPreset`, `TestMcpServer`, `RemoveMcpServer` | [toolset-mechanics](docs/subsystems/toolset-mechanics.md) |
| Web search settings | `GetWebSearchSettings` | [toolset-mechanics](docs/subsystems/toolset-mechanics.md) |
| Title and goal settings | `GetTitleSettings`, `GetGoalSettings` | [conversation-policy](docs/subsystems/conversation-policy.md), [goals-routines](docs/subsystems/goals-routines.md) |

Deliberately unserved (the engine answers `UnknownMethod` by design): the collaboration and account surface — sign-in, orgs, repos, clone, uploads, the local→synced profile import, delivery retry (`RetryDelivery`) — the worktree RPCs (`CreateWorktree`, `DeleteWorktree`; a session gets its worktree only through creation-on-demand at admission), and the headless-only `StopEngine`. No UI code calls any of them except `RetryDelivery`; the exact list is pinned by `crates/engine/tests/all/repo_contracts.rs`. See shell-registry for the fence.

## Boot path

`main` → `holt_ui::run_app` → `AppState::bootstrap` → `EngineHandle::bootstrap` assembles the engine (device id and instance lock under the data dir — `~/.holt` for a release build, `~/.holt-dev` for a debug build; `HOLT_DATA_DIR` overrides) and connects a memory `RpcClient`. The boot gate resolves immediately — local scope, ready connection, no sign-in wall. Per-feature startup policy (which files fail loudly, which adopt legacy rows, which reconcile) lives in the owning pages.

## Data on disk

Plain JSON/JSONL under the data dir. The records below are engine-owned and written by the engine, atomically (tmp + rename) where a whole file is replaced; whether a missing or malformed file loads empty, adopts legacy rows, or fails loudly is a per-file policy that lives in the owning page:

- `chats.json`, `spaces.json` — shell-registry
- `transcripts/<chatId>.jsonl` (+ legacy snapshots), `history/<chatId>.jsonl`, `usage/<chatId>.jsonl`, `usage/archive.jsonl` — persistence
- `queues/<chatId>.json` — conversation-policy, goals-routines
- `provider-credentials.json`, `provider-store.json`, `provider-settings.json`, `provider-logos/` — provider-transport
- `provider-mode/<chatId>.json` — modes
- `turn-changes/<chatId>/<messageId>.json` — workspace-git
- `editor-writes/<path hash>` — [write-coordination](docs/subsystems/write-coordination.md)
- `subagents/<parentChatId>/` — subagents; its `workflows/<runId>/` — workflows
- `orchestration/<rootChatId>/` — task collections under a main chat: `state.json` (versioned task records, send and share receipts, the root's parallel limit, main-timeline index/cursor, report index), `timeline/` and `reports/` bodies, per-task documents (History, transcript, supplement payloads), background, run-indexed evidence, per-operation evidence objects and documents, and `conflicts.json` — persistence, [write-coordination](docs/subsystems/write-coordination.md)
- `images/` — workspace-files
- `mcp-presets.json` — engine-owned MCP preset installations, preferences (`enabled`, `disabledTools`, `readOnly`), and credentials (including optional DCR `clientSecret`) ([toolset-mechanics](docs/subsystems/toolset-mechanics.md)). Plaintext, private to the OS user (0600 on Unix, user data directory ACLs on Windows); other programs running as that user can read it. Excluded from import, export and diagnostics.
- `mcp.json`, `web-search.json`, `search-backends.json` (user-written), `title-settings.json`, `goal-settings.json`, `skill-settings.json`, `permission-mode-default.json`, `routines.json` — their owning pages
- `device-id` (plain text), `engine.lock`, `logs/` — shell-registry
- `ui-settings.json`, `composer-defaults.json`, `agent-identities.json` — the UI's own device preferences, not engine records: written by the UI with the same tmp + rename discipline, and described where they live — [`settings.rs`](crates/ui/src/settings.rs), [`settings/composer.rs`](crates/ui/src/settings/composer.rs), [`agent_avatar.rs`](crates/ui/src/transcript/agent_avatar.rs) (the avatar half in [subagents](docs/subsystems/subagents.md))

## Provenance

- GPUI comes from `gpui-kit` with its component and asset features disabled. `gpui-pre` is the Kit's compatibility name for its default backend — official GPUI 0.3.0 since gpui-kit 1.0 — and `x11` its Linux X11 backend; both are opt-in features and stay listed. The requirement is `~1.0` because the Kit moves GPUI only in minor releases: a GPUI upgrade is a deliberate manifest edit, never a plain `cargo update`. `Cargo.lock` pins the exact official `gpui` stack, and the toolchain pin in `rust-toolchain.toml` tracks the Rust that stack and the `gpui-pre-macros` derives the Kit still re-exports build on. Holt owns the UI integration and its small Tokio bridge, not a GPUI fork.
- `LICENSE` is GPL-3.0; the exception is `crates/core`, which keeps the MIT license of the pi packages it was ported from.
