---
name: code-review
description: "Review a diff, a branch, or a PR against its acceptance criteria — and commit on APPROVE when asked. Use for 帮我 review，没问题就 commit and any pre-merge review."
---

# Code Review

A review answers one question: does the change deliver what it was meant to
deliver, without breaking what it touches? Judge that, not taste.

## Find the spec

The acceptance criteria live in the linked issue (`## Acceptance Criteria`,
`## Fence`), or in the PR body when the spec is in the PR — its What / Why,
Fence, and Verification are then the criteria (see Pull Requests in
[CONTRIBUTING.md](../../../CONTRIBUTING.md#pull-requests)). A change with
neither has that absence as its first finding.

## Check four things

1. **Acceptance criteria, one by one.** Each needs evidence in the change —
   a test or a command that would fail without it — not a sentence saying it
   holds. Read the Fence the same way: a diff outside it is a finding.
2. **The real runtime path.** Start where the change is entered — the RPC
   arm, the action handler, the queue — and follow it through callers and
   state beyond the changed lines. The checklist is Reviewing a change in
   [docs/subsystems/README.md](../../../docs/subsystems/README.md#reviewing-a-change).
   The crate boundaries are stated once, in
   [ARCHITECTURE.md](../../../ARCHITECTURE.md), and the coding rules in
   [docs/CODE-STANDARDS.md](../../../docs/CODE-STANDARDS.md): read them there,
   not from memory.
3. **Whether the tests would catch a regression.** For a fix: does its test
   fail on the old code? For a new contract: is it asserted, or only logged?
   Run the tests you rely on and say which you did not run. A change to a
   documented contract updates its owning subsystem page in the same change.
4. **What no lint sees.** CI already rejects a `git2` or `holt-core`
   dependency outside `engine` and a direct `std::fs` write in `crates/ui`.
   What is left for a reviewer is the indirect route: a write through a
   helper, a path that bypasses the engine, a lock held across an `.await`,
   an `unwrap` on input that can fail.

## Report

1. The verdict: `APPROVE` or `REQUEST_CHANGES`.
2. The findings that decide it — each with a location (`path:line`), what is
   wrong there, and the fix or the test that would catch it. Blockers first.
3. What you ran, and what you did not.

When the request was to review and commit: commit only on `APPROVE`, only
what was reviewed, under a `type(crate): summary` subject. On
`REQUEST_CHANGES`, report and stop — the fix is a separate decision.
