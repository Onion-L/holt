//! Terminal panel: an `alacritty_terminal`-backed
//! emulator fed by the engine's PTY stream over the generic RPC client.
//!
//! - [`emulator`] — pure Term + vte state machine (bytes in, grid out);
//! - [`view`] — cell palette, keystroke→bytes encoding, input coalescing, and
//!   the custom grid-painting element (a terminal pane or a read-only log);
//! - [`log`] — the read-only process log that reuses that grid;
//! - [`panel`] — session-scoped tabs, subscriptions with reconnect backoff,
//!   drag-reorder, and the Cmd/Ctrl+J toggle action.
//!
//! Method names come from `holt_rpc::methods` and wire types from
//! `holt_proto` (`TerminalSession`, `TerminalEvent`) — the same contract the
//! engine serves.

pub mod emulator;
pub mod lifecycle;
pub mod log;
pub mod pane;
pub mod panel;
pub mod view;
