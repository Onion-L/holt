---
name: gpui
description: "Where a trusted GPUI answer comes from (locked sources, crates/ui call sites, reproducing tests); how to trace and test a render, input, focus, or async bug."
---

# GPUI

GPUI is pre-1.0 and Holt's copy is whatever `Cargo.lock` says, so an answer
from memory or from another version's docs does not count. A trusted answer
comes from one of three places, in this order.

## 1. The locked source

`Cargo.lock` picks the exact crates; this prints where they are:

```bash
cargo metadata --format-version 1 --locked \
  | jq -r '.packages[] | select(.name == "gpui-kit" or .name == "gpui-pre") | .manifest_path'
```

Holt depends on the `gpui-kit` facade under the name `gpui`, components and
assets off; `gpui-pre` is the engine under it — `Window`, `App`, `Entity`,
the element and layout traits, the test contexts. Before relying on an API,
read its signature and body there: `src/window.rs`, `src/app/` (its
`test_context.rs` and `visual_test_context.rs` are the test drivers),
`src/element.rs`, `src/elements/` (`div.rs`, `list.rs`, `text.rs`, …),
`src/interactive.rs` (the input events), `src/key_dispatch.rs`, and
`src/test.rs` (the `#[gpui::test]` attribute).

## 2. An existing call site in `crates/ui`

A pattern that already runs here beats one that works elsewhere. Search for
the API and copy the nearest real use, with its IDs, handles, and where it
keeps its tasks:

```bash
rg 'track_focus|on_key_down' crates/ui/src
```

## 3. A test that reproduces the interaction

UI tests are inline — `#[cfg(test)]` at the end of the source file — and
drive a real window. Start from one that already reproduces the behavior:

| To work on | Start from |
| --- | --- |
| Keys reaching a picker while its input has focus | `crates/ui/src/shell/file_lookup.rs`: `track_focus` on the card puts it on the key path, `focus_pending` hands focus over during render, `on_key_down` bubbles up from the input |
| Focus that must survive a re-render | `crates/ui/src/settings/providers.rs`, `the_key_field_keeps_focus_when_the_dialog_rerenders` |
| A scrollable inside a scrolling list | [nested-scroll-containers-isolate-wheel-events](../../../docs/DECISION.md#nested-scroll-containers-isolate-wheel-events): `.occlude()`; a bubble-phase wheel handler is not enough |
| Wheel deltas on one axis | `crates/ui/src/markdown/render.rs`, `code_block_scroller_scrolls_x_and_ignores_vertical_wheel` |
| A custom `Element` (layout, prepaint, paint) | `crates/ui/src/composer/input_element.rs`; also `terminal/view.rs`, `files/editor.rs`, `layer.rs` |
| A page test with a fake engine and a visual window | `crates/ui/src/settings/providers/test_support.rs`: `providers_harness`, then `click` and `pump` |

## Tracing a bug

Reproduce first — the smallest interaction, or a test — then check in this
order and stop at the first boundary that is wrong:

| Symptom | Check |
| --- | --- |
| State changed, pixels stale | Which `Entity<T>` owns the value; was it mutated through `update` with `cx.notify()`; does the view read that entity? |
| A shortcut does nothing | The action is bound in the context the focused element declares (`key_context`), that element is mounted with `track_focus`, and no child stops propagation first |
| A click or hover misses | The stateful element has a stable, sibling-unique `ElementId` and a hitbox; paint order |
| Inner scroll moves the outer list | `.occlude()` on the nested scroll area — the decision above |
| A result lands on a closed view | Where the `Task` is stored; a `WeakEntity` captured; a failed `update` treated as shutdown |
| The UI stalls during load or search | CPU and blocking I/O moved to `background_spawn`, with only the state update back on the foreground |
| Geometry wrong, overlay clipped | Custom element phases: layout in `request_layout`, bounds and hitboxes in `prepaint`, paint in `paint`; `with_content_mask` for intended overflow |
| Frame time grows | What invalidated, how much was laid out and shaped, what was painted — before changing abstractions |

The rule behind GPUI's re-entrancy failures: a lease is exclusive, an
entity's or a window's. Inside `entity.update(cx, |value, cx| …)` use
`value`; taking the same entity by handle again from within — even through
a callback — panics with "already being updated", and a window that is
mid-dispatch answers "window not found".
`crates/ui/src/app_menus.rs` (`with_active_window`) and
`crates/ui/src/chat_usage.rs` (`ring`) are the local cases, solved by
deferring and by passing the value in.

Tasks are created in constructors or event methods, never as a render side
effect; replaceable work lives in `Option<Task<_>>`, where storing the new
task cancels the old one.

## Choosing a test

Pick the lowest layer that can fail:

- Pure reducers, derived values, ordering: an ordinary Rust test.
- Entity notifications, subscriptions, task cancellation: `#[gpui::test]`
  with `TestAppContext`, driving async work with `run_until_parked()`.
- Render, focus, key dispatch, hitboxes, scroll: `VisualTestContext` with a
  simulated event (`simulate_keystrokes`, `simulate_click`,
  `simulate_event`) and `debug_bounds("<element-id>")` for geometry — all in
  `gpui-pre`'s `src/app/test_context.rs`.

A bug fix leaves behind the smallest test that fails again if the same
boundary regresses. Run the focused test, then `cargo test -p holt-ui` and
`cargo fmt --all`; widen to the workspace check and Clippy when the change
crosses crates.
