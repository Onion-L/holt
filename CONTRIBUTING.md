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

- Keep PRs small and scoped; one behavior change per PR.
- Describe the user-visible behavior and how you verified it.
- Make sure the checks above pass before requesting review.

## Releases

Pushing a `v*` tag runs the Release workflow. The tag must match the
`workspace.version` in `Cargo.toml` — the workflow fails closed on a
mismatch, so the release procedure is:

1. Bump `workspace.version` in `Cargo.toml` and add the entry to
   `site/src/pages/changelog.astro`.
2. Commit as `chore: bump workspace version to X.Y.Z`, then
   `git tag vX.Y.Z` and push the commit and the tag.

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
