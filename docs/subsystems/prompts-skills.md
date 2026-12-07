# Prompts and skills

What the model is told before it acts: the ordinary main-chat system prompt (a universal template plus every `AGENTS.md` on the walk from the filesystem root down to the chat's cwd) and the skills catalog — three standard roots scanned fresh on every use, advertised metadata-only, and invoked as inline mentions whose linked form is path-authoritative.

Not here: the tools a Turn mounts (see toolset-mechanics — skills change what the model *knows*, not what it can *do*); the mode-specific prompt blocks (see modes); compaction, which rewrites the History, not the prompt (see conversation-policy).

## Responsibilities and sources of truth

| Part | Responsibility | Source |
| --- | --- | --- |
| System prompt | A universal template (`system_prompt.md`) instantiated with the chat's cwd and rendered with the mounted tool names (the `{{available_tools}}` placeholder, filled after every mode/child/tool filter so it names exactly the request's surface), plus workspace instructions: every `AGENTS.md` found walking from the filesystem root down to cwd is appended, under a character budget allocated nearest-first, so workspace knowledge lives in `AGENTS.md` files and never in the universal template | [`crates/engine/src/agent.rs`](../../crates/engine/src/agent.rs) (`system_prompt`, `available_tools_block`, `AGENTS_INSTRUCTIONS_BUDGET`), [`system_prompt.md`](../../crates/engine/src/system_prompt.md) |
| Skill roots and catalog | Skills are referenced in place — nothing is copied, moved, or persisted; the filesystem is the registry and every use rescans, so there is no cache and no invalidation problem. Three standard roots (project `.agents/skills` at the cwd, personal `~/.agents/skills`, Holt's own under the data dir) with root precedence; shadowed entries stay reachable by path. `ListSkills` is the one read: a fresh scan per call, replying the invocable entries with their source root, the shadowed entries, and load diagnostics | [`crates/engine/src/skills.rs`](../../crates/engine/src/skills.rs) |
| Advertising | A metadata-only `<available_skills>` block appended to the system prompt when the catalog is non-empty. Its budget is 2% of the resolved model's context window (about four characters per token), with an 8000-character fallback when the window is unknown. Descriptions clamp to 160 chars, then share the remaining space round-robin measured on the XML-escaped rendering (`&` counts five chars, a quote six), each cut paying its `…` out of the same budget — a hard ceiling the final block cannot exceed; trailing skills are omitted only when even names and locations exceed the budget. Skills set to manual-only are filtered before the budget counts, so they cost no prompt context until a mention injects them (ADR-skill-advertisement-opt-out-is-per-skill-device-setting). The model self-serves full `SKILL.md` content through the mounted read tool, and the Context report presents advertised skills behind one collapsible Skills group without rewriting that prompt | `skills.rs` (`listing_budget`, `skills_block_for_context_window`), `agent.rs`, [`skill_settings.rs`](../../crates/engine/src/skill_settings.rs) |
| Inline mentions | A mention resolves at Turn admission against a fresh catalog: the linked form's path is authoritative (an exact file match against winners *and* shadowed entries, `~` and relative paths expanding against the cwd), falling back to name lookup against the winners; the bare `$name` form resolves by name alone. Resolved mentions prepend their upstream `<skill>` block ahead of the verbatim prompt text; unresolved ones stay ordinary text; a prompt with no `$` never pays for a scan | `skills.rs` (`resolve_mention`, `resolve_prompt_mentions`) |
| Legacy invocations | The retired `invokeSkill` queue command survives only as a deserializable legacy shape, migrated to mention text on load | [`crates/engine/src/queue.rs`](../../crates/engine/src/queue.rs) |
| UI cutaways | The composer's `/` menu reads `ListCommands` — the engine's own `compact`, `init`, `plan`, `provider`, `goal`, and `workflow` — and inserts a skill as the linked mention; the transcript renders invocation and `SKILL.md`-read chips; Settings lists the catalog with shadowed and invalid entries, each row and the detail header carrying a mode menu over Auto / manual only / disabled (a frontmatter `disable-model-invocation` pins the skill to manual-only, so its menu offers no Auto) and saving the manual-only set through `GetSkillSettings`/`SaveSkillSettings` | [`crates/ui/src/composer/slash.rs`](../../crates/ui/src/composer/slash.rs), [`crates/ui/src/settings/skills.rs`](../../crates/ui/src/settings/skills.rs), [`crates/engine/src/rpc/settings.rs`](../../crates/engine/src/rpc/settings.rs) |

## Runtime path

1. **Ordinary main-chat Turn admission** builds the system prompt: template + cwd, then the `AGENTS.md` walk under its budget, then the skills block when the catalog is non-empty — minus frontmatter `disable-model-invocation` entries and the settings' manual-only names (ADR-skill-advertisement-opt-out-is-per-skill-device-setting).
2. **The catalog** is scanned fresh: the three roots in precedence order; winners are invocable, losers are listed as shadowed with their load diagnostics.
3. **The user's prompt** is rewritten for the model: each resolved mention's `<skill>` block is prepended (blocks joined, the text kept verbatim after), and the chips ride the transcript entry so the transcript shows exactly what was injected.
4. **The model self-serves**: it reads a `SKILL.md` through the ordinary read tool when it wants the full instructions; the decode path collapses that read into a chip.

## Constraints, state, and failure behavior

- **No skill state exists.** No copy, no install record, no cache — deleting a skill from its root removes it from the next scan; a skill present in two roots resolves by precedence unless the mention carries a path, which bypasses shadowing entirely.
- **Manual-only is a preference, not skill state** (ADR-skill-advertisement-opt-out-is-per-skill-device-setting). The engine-owned record (`skill-settings.json` in the data dir; missing, empty, or corrupt loads as the defaults and a corrupt file is left untouched for the next save to repair) gates only the advertisement block: a manual-only skill still resolves mentions, still collapses its `SKILL.md` reads into chips, and still lists in the `/` menu. The record reads fresh per prompt build — a save lands from the next Turn, no restart — and a save changes the cached prompt prefix once, which is what a model-visible toggle costs.
- **Budgets degrade, never fail.** Descriptions first clamp, then share the remaining character budget round-robin; only an oversized minimal catalog drops trailing skills. A pathological `AGENTS.md` cannot crowd out the task. None of it errors the Turn.
- **A mention resolves when the queue admits the item**, against that moment's catalog — never frozen at submission.
- **No host-side substitution**: the model sees the upstream `<skill>` block verbatim; the mention's arguments are ordinary prompt text.

## Verification

```sh
cargo test -p holt-engine skills
cargo test -p holt-engine agent
```

The suites cover the three-root scan and precedence/shadowing, path-first name-fallback mention resolution (including shadowed-by-path reaches), prompt rewriting (blocks prepended, text verbatim, `$`-free prompts skip the scan), the mounted tool block (every built-in tool named, no placeholder left), nearest-first `AGENTS.md` allocation under a scarce budget, budget truncation, manual-only filtering (a name moved only by the settings record leaves the block while the catalog — and with it the read-collapse map and mention resolution — stays complete, unioned with the frontmatter flag), and the `GetSkillSettings`/`SaveSkillSettings` round trip over the real engine (normalize on save, reload after a fresh assemble on the same data dir).
