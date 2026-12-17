# Retros — the lessons log

A pure error-pattern archive: what merged work got wrong, and the rule that
would have caught it. Successful work, correct decisions, and selections
that caused no rework **never** land here — that is
[DECISION.md](DECISION.md)'s opposite face (it records why right; this
records what counts as wrong).

<!-- reviewed-through: (none yet — the first review starts here) -->

## How entries are made

The day's merged commits are reviewed along history — nightly by a routine
when one exists, or before each session's first change otherwise — looking
for exactly these shapes:

1. **Fixed twice** — a fix that needed another fix. The second fix is the
   evidence the first was incomplete: it missed a package, a surface, or a
   step of the flow.
2. **Should not have merged** — shipped past a red it explained away, or
   with a known issue left unfixed.
3. **Verified too thinly** — fixed without reproducing on the surface where
   it was reported (a GUI report verified in the engine, a WSL report
   verified on macOS).
4. **Process incidents** — wrong files shipped under a subject, a known
   hole left in a document until the retro found it.

An author who catches their own miss adds the entry directly; the review
catches the rest.

## Entry format

One bullet: the rule, the why, the evidence (commit or issue), ending with
the seen-counter:

```
- <the rule>. <why it exists>. <evidence>. Seen N× (dates)
```

`Seen` counts **different days the review found it**, not occurrences.

## Promotion

A lesson seen on 3 or more separate days has proven it recurs: it moves
into [CODE-STANDARDS.md](CODE-STANDARDS.md) as a standing rule, and this
file keeps only a one-line "Moved" note. Nothing becomes a standard by
intuition — three strikes is the only gate.

## Entries

- Never read an entity from a child render while that same entity is already
  being updated; pass the derived state down from the caller. The usage ring's
  `pickers.read(cx)` inside `Pickers::render_footer` panicked on startup, while
  its isolated preview used a different owner and stayed green; the regression
  test must mount a full Shell with an existing usage frame (user report).
  Seen 1× (2026-11-18).

- Before deleting prose as "duplicated," verify every fact in it has
  another home — a section is only removable when each of its facts lands
  somewhere first. A pointer-style rewrite of AGENTS.md claimed zero
  duplication and dropped three code-style bullets that existed nowhere
  else; they had to be rebuilt from git history
  (c526a91). Seen 1× (2026-10-14).
- A reimplementation of an algorithm is not a test of it. When the real
  harness is blocked, the blocker is the finding — the URL-wrap fix's
  replica script "passed" while the vendored suite, once runnable, caught
  the same dangling slash surviving through the hard-break fallback path
  the replica never modeled (issue #44, fixed before commit).
  Seen 1× (2026-10-15).
- A reference sweep for a deleted or renamed document greps every form
  the name takes — the path, the path split across a comment line break,
  the bare page name in prose ("see toolset") — not just one. A sweep
  that claimed "every dead file reference" missed
  `docs/research/mugen-pretext.md` wrapped across two lines in
  `transcript/model.rs`, and five subsystem pages still named the
  pre-split `conversation-runtime`, `toolset`, and `ui-shell` pages
  (cffdd0c, fixed again in 9219a26). Seen 1× (2026-10-14).

- An "unused variable" warning for state created on purpose is a feature
  missing its wiring — investigate before deleting. The background-process
  titlebar button computed `menu_open` for its active highlight and never
  wired it; the compiler flagged the variable, the variable was deleted to
  silence the warning, and the button shipped never highlighting while its
  popover was open — found by the user's eye, not by any check (user report).
  Seen 1× (2026-11-04).
- A flaky test is diagnosed by tracing the frames it actually waits for, never
  by widening its timeout. The engine harness's 10 s → 30 s bump on a
  cross-platform CI hang (ec5f19c) read the symptom as a slow runner; the test
  waited for an `idle` frame that could never come, because the restarted
  engine resumed the interrupted Turn, the resume consumed the scripted reply,
  and its own Turn then errored — a state that had already settled before the
  test subscribed. A test that waits for a state must read the watch's current
  value (its opening frame), not only its next change
  (`crates/engine/tests/all/common/mod.rs`, `wait_for_chat_status`).
  Seen 1× (2026-10-23).
- A refresh of shipped data is verified on an install that booted before,
  never only on an empty data dir. Boot wrote its own copy of the catalog
  into `provider-store.json`, and that copy stood in front of every later
  catalog — yet every fixture starts empty, so the copy was the catalog and
  no test could see the shadow: the 2026-11 models.dev refresh passed three
  reviews while the OpenAI picker still listed GPT-4 beside GPT-6 (user
  report; ADR-provider-overlay-carries-overrides-not-a-snapshot).
  Seen 1× (2026-11-27).
- A filter over state that is still loading is verified with it on its way,
  never only once it has landed. The fetch dialog "drops the ids the
  provider already offers" by reading the panel's model list as it opens:
  clicked before the list landed, it offered the provider's own models
  back, and Add filed a blank record over the catalog's — a `glm-5.4` with
  max output 8,192 over Z.AI's 131,072 — while every test opened the
  dialog from a settled list (user screenshot;
  ADR-fetched-models-adopt-the-catalogs-record).
  Seen 1× (2026-11-27).
- A content-sized layout must be verified on the rendered surface before it
  gets a fixed cache frame; element bounds and interaction tests alone do not
  catch overflowing glyphs. The fetch dialog's 56px cached rows painted over
  one another while the full UI suite passed; their natural height was 60px,
  so the fixed frame and the cache were removed (user screenshot).
  Seen 1× (2026-11-27).
- A claim that a stream "necessarily" picks up a change is tested through
  that stream, on the case that moves the least. The checkout's identity
  labels shipped green on a one-off `GetCheckoutDiff` read and a decision
  sentence saying a branch switch always re-keys the watch — true only for
  the switches tried, where HEAD's sha moved; a same-commit switch
  (`git switch -c`, `--detach HEAD`) leaves the checksum still, the watch
  dropped the frame, and the Changes summary kept the old branch (user
  report; ADR-checkout-diff-watch-gates-on-head-identity-too).
  Seen 1× (2026-12-04).
- An edge case the PRD names is exercised as a transition out of the happy
  state, never only as an opening state. "The working directory goes away"
  was tested as an opening snapshot without the checkout; with a frame
  already on screen the watch skipped the failed capture, and the summary
  kept stale statistics and a clickable entry (review;
  ADR-checkout-diff-watch-retires-an-unreadable-checkout).
  Seen 1× (2026-12-04).
- A claim that a resource stops with its last user is verified on the
  resource's side, never by the client dropping its own handle. "A hidden
  panel runs no background capture" was pinned by the UI's bookkeeping
  while the in-memory transport kept the idle stream — and the engine's
  watcher — alive until its next frame; a live subscriber count on the
  fake engine failed on its first run (review;
  ADR-stream-receiver-drop-cancels-server-side-at-once).
  Seen 1× (2026-12-04).
- A change gate is tested against every field its consumers read, with a
  case that moves only that field. The diff watch's gate was keyed on the
  checksum; a same-commit branch switch got it widened to head identity,
  then a file added past the patch cap — identical capped patch, moved
  summaries — got it widened again, and the summary had been stuck at the
  first frame's counts in between (review, twice;
  ADR-checkout-diff-watch-gates-on-the-summaries-too).
  Seen 1× (2026-12-04).
- An integration test that rests on a timing premise proves that premise
  through an observable the alternative cannot produce, or reports that the
  premise failed. "The probes flushed the post-attach pass" was true only
  once the fs watcher had attached; under suite load the probe frames came
  from the 2 s polling fallback instead, and the two-checkout retirement
  test passed vacuously in two runs out of two while printing nothing a
  green run shows — the probes now have to answer faster than a poll can,
  and the test prints `premise void` and skips its assertions otherwise
  (author's own catch during review fixes;
  TASK-05-final-acceptance §8).
  Seen 1× (2026-12-04).
- A reaction to a filesystem loss that waits on an fs event is verified on
  the platform whose watcher reports nothing when its own root is lost. The
  unreadable-checkout retirement was green on macOS and Linux and timed out
  on Windows CI: notify's Windows backend completes the read with an error
  it never forwards, so no event reached the loop and the covered root never
  polled — its last frame stood (run 47363439884;
  ADR-checkout-diff-watch-probes-root-presence).
  Seen 1× (2026-12-05).
- A flow whose outcome is the engine's refusal is tested against the engine,
  never a fake that accepts everything. The builtin Base URL edit passed a
  test whose fake took any id in `SaveCustomProvider` while the engine
  refuses a catalog id — and the fake's own builtins were the ids the
  add-dialog tests created their "custom" providers under (review).
  Seen 1× (2026-12-05).
- A save that orders two writes is tested with the first one failing. The
  Configure dialog's comment said a definition error never paired with a key
  write; the key write ran whatever the definition's save had said, and no
  test made the definition fail (review).
  Seen 1× (2026-12-05).
- Two writes that must agree are tested with each one failing in turn, and
  the recovery from the second failing belongs to the engine. Ordering the
  Configure dialog's writes fixed the first one's failure and left the
  second's: the key's write failed after the definition had landed, and the
  new endpoint stood beside the old key, ready to receive it (review, a
  second fix to the same save;
  ADR-provider-definition-and-key-land-as-one-operation).
  Seen 1× (2026-12-05).
- A form's close retires every draft it holds. The Configure dialog's Cancel
  only re-masked the key field, so a cancelled draft stayed behind — masked,
  passing for the stored key on reopen, and riding the next save (review).
  Seen 1× (2026-12-05).
- A test that waits a fixed time before acting is hiding the window it
  should exercise. The watch subscription tests slept 400 ms before mutating
  so that the first frame and the watcher's seed — two reads of one disk —
  agreed; a checkout moved away inside that window was in the list, carried
  by nothing, and its frame stood for good (review;
  ADR-checkout-diff-watch-opens-on-one-read).
  Seen 1× (2026-12-05).
- A guard's test is run once with the guard removed before it is trusted.
  Two of this round's guards passed their tests with the fix gone: one
  asserted on a fake's call log that a task not yet run never reaches, the
  other exercised a writer that does not share the slot under test — and a
  pause meant to expose a half-applied save held the credential lock, which
  made the stale key unreadable, so every reader queued behind it and read
  the new one (author's own catch during review fixes).
  Seen 1× (2026-12-05).
- A window between two writes is closed for every reader, not for the one
  in front of the author. The one-operation save left the definition
  published before its key was written, and the Settings page's own guard
  held back only its own Test; a probe, an admission or a title task in
  another task read the new endpoint beside the old key (review;
  ADR-provider-definition-and-key-land-as-one-operation).
  Seen 1× (2026-12-05).
- A branch for something new to the store is tested against an id the store
  has seen before. The failure branch assumed a definition with no
  predecessor had no stored key to strand; a removed provider leaves one,
  and the rebuilt definition stood beside it (review;
  ADR-provider-definition-and-key-land-as-one-operation).
  Seen 1× (2026-12-05).
- A read that updates bookkeeping shared with other consumers delivers what
  it found to all of them. The opening list made its capture the checkout's
  last frame and showed it to one subscriber, and the debounce then had
  nothing to send the rest; fixing that direction found its twin, a failed
  opening read clearing the frame the deciding read needed to retire
  (review; ADR-checkout-diff-watch-opens-on-one-read).
  Seen 1× (2026-12-05).
- A blocking call that binds a watcher to a path is not one read of that
  path. The attach recorded the directory standing there after `watch`
  returned and trusted the stream; on macOS that call stops one FSEvents
  stream and starts another since now, so a checkout swapped in while it
  ran could leave a stream reporting nothing — under an identity every
  later probe called steady, so nothing polled it either. Green at rest, a
  timeout on macOS CI under load (run 47535516095), until the attach read
  both sides of the call and took the watch again
  (ADR-checkout-diff-watch-takes-its-watch-on-one-directory).
  Seen 1× (2026-12-06).
- A timing premise fixed in one test is swept across every test built on
  it. 89052164 re-parked the refusal test's queue behind a running Turn
  and left two siblings on the interrupt-then-send shape; the next CI run
  failed on one of them, and all three now share one helper (72a5810c).
  Seen 1× (2026-12-05).
- A later task that changes a wire shape or a mounted surface re-runs the
  earlier suites that compare it whole, not only its own filter. Adding
  `counts.conflicts` and mounting `request_development` left two task-list
  RPC cases and one task-runtime unit case asserting the old complete
  object; every per-task filter stayed green, and only the
  whole-workspace run at the end of the phase found them (author's own
  catch on the dynamic-orchestration branch, before its merge).
  Seen 1× (2026-12-17).
- A test's "settled" wait is the engine's own precondition for the call
  that follows, not the nearest idle frame. The restore case waited on the
  queue watch alone while `RestoreTurnChanges` also requires the driver's
  flag to be quiet — cleared one lock acquisition after the idle frame —
  and failed with "a Turn is running" in one run out of two; the helper
  now retries that named refusal until its deadline
  (`crates/engine/tests/all/orchestration_restore.rs`, `restore`; author's
  own catch).
  Seen 1× (2026-12-17).
- An input touched from `render` is written only when its value changes.
  The task controls strip cleared its note row on every frame of a tab with
  nothing pending, and `ComposerInput::set_text` emits `Edited` and
  notifies even for an empty-to-empty write — the Shell re-rendered forever
  at a full core, invisible to the strip's own tests (none rendered an idle
  tab) and found by `sample` on the hung suite; `TaskControls::clear` now
  returns early when it is already clear (author's own catch).
  Seen 1× (2026-12-17).

## Moved

(none yet)
