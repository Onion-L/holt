# External Agents (Antigravity)

An external Agent is a first-layer execution choice beside the Holt Agent: it keeps its own base prompt, reasoning loop, native tools, and dynamic model catalog, while Holt keeps the chat, queue, transcript, permissions, recovery, and orchestration. Antigravity is the first supported external Agent, driven over ACP v1; it is never a Provider. The feature is experimental and opt-in: until Settings → Agents enables it, nothing external exists in the UI or admission.

Not here: the Provider catalog and Holt Agent loop (see provider-transport and run-loop — unchanged, and an external target never falls back to them); Plan/Provider/Goal mode semantics (see modes and goals-routines — external Turns reuse them through the host bridge); the permission gate's own rules (see permission-gate — external callbacks enter through the same hook).

## Responsibilities and sources of truth

| Part | Responsibility | Source |
| --- | --- | --- |
| Wire types | `AgentRef`/`ExecutionTarget` ride `ChatConfig`, `RunRequest`, `Routine.config`, and the title/goal settings. Old JSON without `agent` decodes as Holt; Holt requires a provider, external forbids one, validation runs before any queue checkpoint | [`crates/proto/src/agent.rs`](../../crates/proto/src/agent.rs) |
| ACP connection | `holt-acp` spawns the agent with a controlled cwd/environment, speaks ACP v1 over stdio (`ByteStreams`), streams `session/update`, and routes client callbacks (permission/fs/terminal/elicitation) to an `AcpHandler`. No Holt concepts in this crate | [`crates/acp/src/connection.rs`](../../crates/acp/src/connection.rs), [`session.rs`](../../crates/acp/src/session.rs) |
| Instances | `agent-instances.json` (0600, atomic): non-secret records + the experimental opt-in. API keys live in the credential store under `agent-instance/<id>`. A malformed file loads leniently, blocks only external Agents, and is never overwritten | [`crates/engine/src/agents.rs`](../../crates/engine/src/agents.rs) |
| Runtime | Selection order override → compatible PATH → active managed; version window `>=1.5.22 <2` plus capability probing; `AGY_CLI_DISABLE_AUTO_UPDATE` on every child; digest leases pin releases in use | [`crates/engine/src/antigravity/runtime.rs`](../../crates/engine/src/antigravity/runtime.rs) |
| Managed installs | Google manifest (allowlisted host/path, SHA-512 mandatory), streamed download under size/disk floors with cancellation, strict single-file archive validation, side-by-side versions, probe, then atomic `active.json` swap. Failures leave the old release serving | [`crates/engine/src/antigravity/release.rs`](../../crates/engine/src/antigravity/release.rs) |
| Profiles | Per-instance `--gemini-dir` profiles (0700, sha256 of id) with scrubbed environments: ambient `GOOGLE_*`/`GEMINI_*`/`AGY_*`/`BROWSER` dropped wholesale, only the chosen auth config injected. OAuth tokens stay with `agy`; Holt never reads them | [`crates/engine/src/antigravity/profile.rs`](../../crates/engine/src/antigravity/profile.rs) |
| Auth operations | Browser loopback login driven by `agy`'s own `authenticate`, verified API-key login stored only after a probe session succeeds, pasted-callback delivery restricted to loopback `/auth/callback`, sign-out via runtime `logout` + key/profile cleanup | [`crates/engine/src/antigravity/auth.rs`](../../crates/engine/src/antigravity/auth.rs), [`auth_ops.rs`](../../crates/engine/src/antigravity/auth_ops.rs) |
| Catalog | Models/thinking discovered live from `session/new` configOptions (never hardcoded); cached per instance with `stale` after failed refresh; a vanished model is an admission failure, never a substitution | [`crates/engine/src/antigravity/catalog.rs`](../../crates/engine/src/antigravity/catalog.rs) |
| Sessions | One native segment per (agent, instance) span: persisted bindings (`creating→ready→replacing→closed`), lazy resume, model switches via `set_config_option` inside the segment, agent/instance switches retire and reopen. `session/load` replay is reconciliation only, never re-execution | [`crates/engine/src/antigravity/session.rs`](../../crates/engine/src/antigravity/session.rs), [`crates/engine/src/agent_sessions.rs`](../../crates/engine/src/agent_sessions.rs) |
| Execution | One prompt to settlement: events normalize to Holt shapes (text/thinking/tool/diff/terminal/plan/usage), tool ids re-mint stably per segment, quiescence requires prompt-resolved + no active tools + no callbacks in flight. Native callbacks enter the same journaled gate hook as Holt tools; the sink folds into the chat's single assistant entry and History | [`crates/engine/src/antigravity/execute.rs`](../../crates/engine/src/antigravity/execute.rs) |
| Host bridge | Loopback Streamable-HTTP MCP server per session (random port + bearer): the Turn's assembled tools minus read/write/edit/bash (native), user MCP tools proxied via the pool with deferred schemas (`holt_mcp_tools` loader), every call authorized before execution | [`crates/engine/src/host_mcp.rs`](../../crates/engine/src/host_mcp.rs) |
| Handoff | On segment switch: compaction summary + bounded verbatim History tail (thinking stripped) + Plan/Goal state + cwd + current request, as an internal prompt prefix; the transcript bubble keeps only the user's text | [`crates/engine/src/handoff.rs`](../../crates/engine/src/handoff.rs) |
| Checkpoints | A Turn-level Git window (HEAD + stored before-sides) sealed Complete only when quiescent and every change measured exactly; otherwise Incomplete with a reason. Rewind nets external files with Holt steps and refuses whole on any incomplete coverage or unrecorded change | [`crates/engine/src/external_checkpoints.rs`](../../crates/engine/src/external_checkpoints.rs), [`crates/engine/src/rewind.rs`](../../crates/engine/src/rewind.rs) |
| Admission & dispatch | `resolve_with_service` runs before the queue checkpoint (instance → catalog → runtime lease); `AgentRun` carries its `ResolvedExecution` for life; the driver dispatches Holt/external from the one seam | [`crates/engine/src/execution.rs`](../../crates/engine/src/execution.rs) |
| RPC & UI | `ListAgents`/`WatchAgentInstances`/`SaveAntigravityInstance`/`SetAgentInstanceEnabled`/`RemoveAntigravityInstance`/`SetAntigravityExperimentalEnabled`/`ListAgentModels`/`StartAntigravityOperation`/`WatchAntigravityOperations`/`CancelAntigravityOperation`/`SubmitAntigravityCallback`; Settings → Agents page and the composer's agent rail | [`crates/engine/src/rpc/agents.rs`](../../crates/engine/src/rpc/agents.rs), [`crates/ui/src/settings/agents.rs`](../../crates/ui/src/settings/agents.rs), [`crates/ui/src/pickers/provider_model.rs`](../../crates/ui/src/pickers/provider_model.rs) |

## Runtime path

1. **Configure.** The user enables the experiment (Settings → Agents), installs or reuses an `agy` (managed install, PATH, or explicit override), creates instances, and signs each in. Instance state is per-account: profiles, credentials, and model caches never cross instances.
2. **Pick.** The composer picker's agent rail resolves Holt vs an instance; the stored chat config carries the target. Switching is refused at `setChatConfig` when the target is invalid, the instance is unavailable, the mode is Auto review, or Provider Mode is active — queued requests keep the targets they were submitted with.
3. **Admit.** `start_turn` resolves the target before any checkpoint: a disabled instance, missing runtime, or vanished model fails admission with its repair path. No substitute agent, account, model, or API key is ever used.
4. **Execute.** A segment opens (or lazily resumes) with the shared cross-agent appendix (AGENTS.md chain, skills, host-tool note — never the Holt-private loop prompt, never an override). Native tools run natively; Holt-only tools arrive over the host MCP bridge; every mutating callback passes the journaled gate. In Plan Mode the handler refuses all mutations client-side.
5. **Settle.** Events fold into the single assistant entry and History as rounds complete. A fresh segment opens with a "Switched to Antigravity" notice. The checkpoint window seals Complete only on proven quiescence; usage occupancy comes from runtime reports verbatim, other usage stays unbooked.
6. **Switch back.** The Holt Agent reads the same History (foreign thinking stripped by the existing transform); the external segment's native state is simply left behind.

## Constraints, state, and failure behavior

- **Experimental means compatible, not weaker.** Permission coverage, credential isolation, and rewind all-or-nothing keep their full standards; an unverifiable runtime version is refused, not accommodated.
- **Auto review and Provider Mode do not exist for external targets.** Both are refused at config time in both directions; the user changes them explicitly first.
- **Rewind is all-or-nothing across both kinds.** Incomplete external coverage, a missing record between checkpointed Turns, a moved file, or an unrecorded write refuses the whole rewind before anything is written.
- **Backups are bounded by the existing checkpoint rules**: Git worktrees only, ignored/oversized/non-regular files seal Incomplete, nothing outside the worktree is promised.
- **Goal verification and titles** run on the inherited or configured target through disposable sessions; a Holt-configured verifier that stops resolving still falls back to the chat's model, an external one never falls back to Holt.
- **Routines** fix their target (Holt by default, inherited from the spawning chat otherwise); a fire whose instance/model/runtime died records `agent_unavailable`/`model_unavailable` and creates no substitute chat.

## Verification

```sh
cargo test -p holt-acp
cargo test -p holt-engine --lib antigravity
cargo test -p holt-engine --test all -- agents_rpc
cargo test -p holt-engine --test all -- rewind
cargo test -p holt-ui --lib pickers::
```

The suites cover the wire lifecycle against a scripted fake agent (permission-before-write ordering, stable ids, quiescence, nonzero shell exits), instance/profile isolation, manifest trust boundaries and hostile archives, discovery/cache/stale behavior, dual-instance auth secret isolation, catalog separation, mixed Holt+external rewind, dual-direction switching with thinking stripping, and host-tool calls from a native Turn over authenticated MCP HTTP. Real-`agy` contract probing (auth flows, permission routing, resume semantics per version) is tracked separately and gates which versions admission accepts.
