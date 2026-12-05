<!-- Title: the commit convention for the whole change — type(crate): summary. -->

## Issue

<!-- Closes #<N> or Relates to #<N>.
     With no linked issue the spec is this PR. Write
     "None — spec in this PR (ADR <slug> in docs/DECISION.md)" when the change
     makes a load-bearing decision, and make What / Why, Fence, and
     Verification below specific enough to review against: they are the
     acceptance criteria. With neither a linked issue nor that, file the issue
     first. -->

## What / Why

<!-- One short paragraph: the user-visible change, what triggers it, and the
     motivation. Before → after where behavior changes. -->

## Fence

- Allowed: <!-- the crates, modules, and files this change may touch. -->
- Forbidden: <!-- the boundaries, interfaces, or persisted formats that must
                  not change. -->

## Subsystem

<!-- One line per affected subsystem page: the observable change, its trigger,
     before → after (docs/subsystems/README.md, "Describing a change"). A
     refactor that preserves the documented contracts says so here. -->

- `docs/subsystems/<page>.md` — <!-- <change>. Trigger: <trigger>. Before:
     <before>. After: <after>. -->

## Changes

<!-- One line per commit: git log origin/main..HEAD --oneline -->

## Verification

- <!-- A command per acceptance criterion — from the linked issue or from this
     body. -->
- <!-- What was not run, and why. -->

## Changelog

<!-- "none (internal)" or a one-line candidate for site/src/pages/changelog.astro. -->
