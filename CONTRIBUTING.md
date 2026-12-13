# Contributing to Holt

Thanks for your interest! Holt is an experimental project under active
development — things move fast and break occasionally, but contributions are
welcome. Please note that this project follows a
[Code of Conduct](CODE_OF_CONDUCT.md).

## Before You Start

- For bugs and feature requests, open a
  [GitHub issue](https://github.com/Onion-L/holt/issues).
- Read [ARCHITECTURE.md](ARCHITECTURE.md) before touching `crates/rpc`,
  `crates/engine`, or the boot path — it is the source of truth for crate
  topology and the RPC contract.
- For anything larger than a small fix, open an issue first so we can agree on
  the direction before you invest the time.

## Issues

Issues are written from the templates in
[`.github/ISSUE_TEMPLATE/`](.github/ISSUE_TEMPLATE/) — the same two files
serve the web form and `gh issue create --body-file`.

- A **bug** gives the symptom and the **trigger**: the exact conditions that
  make it appear. Once known, add the **acceptance criteria** (given X, when
  Y, expect Z) and the **fence** (what a fix may and may not touch).
- A **feature** gives the idea and the context that motivated it, then the
  acceptance criteria and the fence.
- The first two sections are the required ones. File what you have and say
  what is thin rather than wait for a complete write-up.
- The title is one line describing the behavior, with no `Bug:` prefix — the
  label carries the type. Labels are `bug` or `enhancement`: the templates
  pre-select them in the web form, and a `gh issue create` passes its own
  with `--label`.
- A vulnerability is not a public issue: report it as [SECURITY.md](SECURITY.md)
  says.

## Development Setup

Holt builds on stable Rust. The repo pins the toolchain in
`rust-toolchain.toml`, so `rustup` selects it automatically.

```bash
cargo run -p holt
```

Run it as a debug build: it keeps its data under `~/.holt-dev`, apart from
an installed release's `~/.holt`, and the engine allows one process per
data dir (`HOLT_DATA_DIR` overrides). To try a model run, configure a
provider API key in **Settings → Providers**.

## Checks

CI runs on macOS, Linux, and Windows. Tests and Clippy gate on all three;
formatting and rustdoc on macOS only:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
RUSTDOCFLAGS="-D warnings -A rustdoc::private_intra_doc_links --document-private-items" cargo doc --workspace --no-deps
```

The rustdoc flags are the same as CI's: private items are documented too, so
links in their doc comments are checked, while a link from a public item into
a private one is allowed.

`crates/engine/tests/all/repo_contracts.rs` also runs as part of the test
suite: it fails when a documentation link, a decision-log target, an
`ARCHITECTURE.md` RPC-table name, or an unserved-method exception stops
matching the repository.

Add or update focused tests when you change behavior; do not weaken validation
or error handling just to make a test pass.

The live MCP checks are opt-in. They use temporary engine data and a
scripted model. The GitHub check requests a device code and cancels before
authorization. DeepWiki queries the public React wiki. The Playwright
check runs the pinned package via npx (which may download it) and
opens a loopback page in an isolated browser. Run them only on a machine
prepared for those actions.

```bash
cargo test -p holt-engine --test all mcp_live_rpc -- --ignored --nocapture
```

For manual MCP checks, set `HOLT_DATA_DIR` to a fresh directory before
`cargo run -p holt` and reuse that directory across restarts. Use test
accounts and resources. To verify the [GitHub Device Flow configuration](docs/subsystems/toolset-mechanics.md#constraints-state-and-failure-behavior)
alone, run `cargo test -p holt-engine --test all mcp_live_rpc::github_starts_device_sign_in -- --ignored`.

## Project Conventions

- **The RPC boundary is real.** The UI never links backend logic; it talks the
  typed contract in `crates/rpc`. `crates/ui` is agent-agnostic — it renders
  `MessagePart`s from `holt-doc`, never raw agent events.
- **The engine slice is intentionally narrow.** The collaboration and
  account RPCs (sign-in, orgs, repos, clone, uploads), the worktree RPCs,
  and `StopEngine` are unserved — they reply `UnknownMethod` by design, not
  regression. No UI code calls them except `RetryDelivery`, a known gap.
- **GPUI comes from gpui-kit.** Keep its component and asset features disabled
  unless deliberately adopting them, and check the exact sources selected by
  `Cargo.lock` for API details.
- **Commits** follow `type(crate): summary` — e.g. `feat(ui): …`,
  `fix(engine): …`. Keep each commit focused on one change.

## Pull Requests

- Keep PRs small and scoped; one behavior change per PR. The title follows
  the commit convention — `type(crate): summary` for the whole change.
- Every PR carries the spec it is reviewed against. The default is a linked
  issue (`Closes #<N>` or `Relates to #<N>`), whose Acceptance Criteria and
  Fence the review closes against. A change with no issue carries its spec in
  the PR instead:
  - a decision entry in the same branch when the change makes a load-bearing
    one (`ADR-<slug>` in [docs/DECISION.md](docs/DECISION.md), whose opening
    section states the bar);
  - a body with a spec-grade **What / Why** (the trigger, before, and after),
    a **Fence** (allowed and forbidden scope), and **Verification** (a
    command per criterion). With neither a linked issue nor that body, file
    the issue first.
- [The PR template](.github/PULL_REQUEST_TEMPLATE.md) has the sections. Its
  **Subsystem** part states, for each affected subsystem, the observable
  change, its trigger, and the before/after — see Describing a change in
  [docs/subsystems/README.md](docs/subsystems/README.md#describing-a-change).
  A change to a documented contract updates the owning page in the same
  branch.
- Describe how you verified it, including what you did not run, and make sure
  the checks above pass before requesting review.

## Releases

Pushing a `v*` tag runs the Release workflow. The tag must match the
`workspace.version` in `Cargo.toml` — the workflow fails closed on a
mismatch, so the release procedure is:

1. Bump `workspace.version` in `Cargo.toml` and add the entry to
   `site/src/pages/changelog.astro`.
2. Commit as `chore: bump workspace version to X.Y.Z`, then
   `git tag vX.Y.Z` and push the commit and the tag.
3. Audit the built-in MCP catalog (`crates/engine/src/mcp/presets.rs`): re-verify
   upstream endpoints, OAuth issuers, and pinned local package versions, then run
   `cargo test -p holt-engine --test all mcp_live_rpc -- --ignored --nocapture`
   to confirm keyless presets, Chrome DevTools, and every OAuth flow's
   `authorizing` stage before cutting the release.

If you forget the bump, the workflow fails before building anything; delete
the tag, bump, and re-tag. A tag whose release already exists is refused.

The workflow builds — DMGs for macOS (arm64, x64), a zip plus an Inno
Setup installer for Windows (x64; the arm64 job always ships the zip and
the installer only when Inno Setup installs), and AppImages for Linux (x64,
arm64) — signs and notarizes the macOS ones, and publishes everything to a
GitHub Release with generated notes. It does not run the tests; the CI
workflow gates those on branches and PRs. It needs these
repository secrets: `APPLE_CERT_PEM` / `APPLE_KEY_PEM` (the Developer ID
certificate and its private key as PEM, each base64-encoded — the P12 route
is dead on macos-26 runners, whose `security import` rejects the legacy PBE
containers) and `APPLE_API_KEY_P8` / `APPLE_API_KEY_ID` / `APPLE_API_ISSUER_ID`
(App Store Connect API key for notarization). Locally, `scripts/build-dmg.sh`
does the same build against your own keychain.

## License

By contributing, you agree that your contributions are licensed under the
terms of the [LICENSE](LICENSE) file.
