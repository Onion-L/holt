---
name: Bug report
about: Something is broken or behaves incorrectly. The trigger is what makes it fixable.
title: ''
labels: ['bug']
assignees: ''
---

<!-- A vulnerability is not a public issue: report it privately as SECURITY.md
     describes — https://github.com/Onion-L/holt/security/advisories/new -->

<!-- Title: one line describing the behavior, e.g. "crash when opening a
     worktree with no branches". No "Bug:" prefix — the label carries the
     type. Symptom and Trigger are the required sections; file what you have
     and say what is thin. -->

## Symptom

<!-- One line: what is wrong. -->

## Trigger

<!-- The exact conditions that make it appear: steps, state, input. For a
     bug that only shows under rare conditions this section is the issue —
     write it precisely. -->

## Acceptance Criteria

<!-- Optional until known: what counts as fixed. -->
- <!-- Concrete and verifiable: given state X, when triggering Y, expect Z. -->
- <!-- Edge cases: empty input, a disconnected network, an invalid payload. -->

## Fence

<!-- Optional: what a fix may and may not touch. -->
- Allowed: <!-- the crates, modules, or files the fix may change. -->
- Forbidden: <!-- the boundaries or interfaces that must stay as they are. -->

## Notes

<!-- Optional: expected vs actual, build or version when it matters, related
     issues. -->
