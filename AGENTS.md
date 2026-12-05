# Holt

AGENTS.md is the manual for working in this repository. Most sections point
at the one document to read before the relevant work; "Unserved RPCs" and
"Facts with no other home" carry what has no document of its own. What this
project **is** starts in [ARCHITECTURE.md](ARCHITECTURE.md).

## Architecture and vocabulary

[ARCHITECTURE.md](ARCHITECTURE.md) holds the topology, the hard boundaries,
and the RPC-surface map to the owning pages. Terms live in
[CONTEXT.md](CONTEXT.md); the GPUI API truth is the `gpui-kit` facade and the
exact dependency sources selected by `Cargo.lock`, with the matching GPUI Kit
documentation for background.

## Subsystem design and review

Three reading triggers, all defined in the [subsystems README](docs/subsystems/README.md):
**before changing code** — read the task's page and follow its source links
against the implementation you are about to edit; **before preparing a PR**
— the description gives each affected subsystem's observable change,
trigger, and before/after; **when reviewing one** — identify the affected
subsystem and the actual runtime path, and check the page and its links.
The same README's deletion rules apply to pages that lose their subsystem.

## Code standards

Write and review changes against [docs/CODE-STANDARDS.md](docs/CODE-STANDARDS.md).

## Decisions

Before changing code, read the [docs/DECISION.md](docs/DECISION.md) entries
its index lists under your area's subsystem page: they record why it is the
way it is and what was rejected.

## Lessons

Before changing code, read [docs/RETROS.md](docs/RETROS.md) — what recent
merged work got wrong and the rule that would have caught it.

## Unserved RPCs

The UI renders more than the engine serves. An `UnknownMethod` reply is
usually the contract, not a regression: before "fixing" one, check the
unserved list in [shell-registry](docs/subsystems/shell-registry.md).
`crates/engine/tests/all/repo_contracts.rs` pins that list and fails when the
UI calls into it; the one remaining call site (`RetryDelivery`) is a known
gap recorded on the same page.

## Commands

- Run: `cargo run -p holt` (headed only; no CLI). A debug build keeps its
  data under `~/.holt-dev`, apart from an installed release's `~/.holt`;
  `HOLT_DATA_DIR` overrides.
- Dev loop: `cargo watch -w crates -w apps -x 'run -p holt'` rebuilds and
  restarts the app on save (one-time `cargo install cargo-watch`).
- Test: `cargo test --workspace`; focus with `-p`. `crates/core` live
  provider suites skip unless `HOLT_TEST_LIVE=1`.
- Before pushing, run the checks CI runs — the commands are under Checks in
  [CONTRIBUTING.md](CONTRIBUTING.md#checks).
- Model catalog: `python3 scripts/update-model-catalog.py` refreshes
  `crates/core/src/ai/data/models.generated.json` from models.dev — run by
  hand before a release; review with `git diff --patience`, move the
  allowlists in `crates/core/tests/all/ai_model_catalogs.rs`, then run
  `python3 scripts/test_update_model_catalog.py` and
  `cargo test -p holt-core`.

## Facts with no other home

- UI prototypes go in `crates/ui/prototypes/` by default; use standalone
  HTML files unless another format or location is requested. After a variant
  is chosen and implemented, delete the prototype files so old variants do
  not get confused with current work.
- Commits follow `type(crate): summary` (e.g. `feat(ui): …`); the scope is
  the crate or area the change sits in, comma-joined when a change spans
  several.
- Releases follow the procedure under Releases in
  [CONTRIBUTING.md](CONTRIBUTING.md#releases). The Release workflow runs over
  20 minutes — push and move on; never block a session watching it.
- Issues are GitHub issues, written from the templates under
  `.github/ISSUE_TEMPLATE/` (what they ask for is under Issues in
  [CONTRIBUTING.md](CONTRIBUTING.md#issues)); there is no local tracker.
