//! Task orchestration: one stable identity per piece of delegated work
//! under a main chat, plus the pure state transitions and the storage over
//! it (dynamic-orchestration tech design §3.1–§3.2).
//!
//! The identity and state types live in [`holt_proto::orchestration`];
//! [`model`] validates and applies the actions against them, [`store`]
//! persists one collection per main chat under
//! `orchestration/<rootChatId>/` — the single-writer entry point the
//! driver, the inbox, the watches, and the RPC surface
//! (`crate::rpc::orchestration`) all go through — [`legacy`]
//! verifies whether an already-finished ordinary child call may continue
//! into one of those tasks, [`snapshot`] extracts the reusable context a
//! continuation inherits from its source (§3.3) and freezes it as the
//! task's immutable starting background, [`runtime`] executes one isolated
//! read-only conversation turn in a task's own documents (§3.3 pt 4),
//! [`inbox`] delivers supplements to a working task and absorbs them at
//! the run loop's round boundary without interrupting it (§3.3 pt 5),
//! [`driver`] owns the per-root run table that serializes a task's turns,
//! allocates the root's slots, and drives the state machine around each
//! run (§3.2, §3.5), and [`lifecycle`] is the user-facing lifecycle: the
//! orderly stop, the explicit continue, the restart recovery of mid-run
//! records, and the delete fence (§3.2, §3.3, §3.6 pt 5). Only
//! [`runtime`] calls the model, and only through the ordinary run loop;
//! [`inbox`] touches a task run's chat runtime only to record the
//! supplements it absorbs. [`writes`] is the cross-environment write
//! guard every landing write goes through (§3.6 pt 3), [`evidence`] keeps
//! each change's and each command's record (pt 4), and [`cross_writes`]
//! tells a Turn restore or a rewind who else wrote the paths it is about
//! to put back (pt 5), and [`conflicts`] records the requirements that
//! land on the same lines, freezes the write that walks into one, and
//! applies the user's ruling (pt 2). [`development`] is the turn from a
//! discussion into managed development on the user's own instruction
//! (§3.2, §3.5; task 24), [`gates`] routes a task run's question to
//! the user (§3.3 pt 5), and [`dependencies`] is the same-root execution
//! dependency a task's `depends_on` names: the edges a creation may
//! carry, the prerequisite judgment an admission turns on, and the wake
//! a passing review result calls (§3.5; task 27), and [`tools`] is the
//! main agent's dispatch surface — the five tools an ordinary main Turn
//! mounts to view, create, supplement, adjust, and stop managed tasks,
//! each through the same service functions the user's RPC commands call
//! (§3.5; task 28), and [`routing`] is the ordinary main-chat send's
//! single-destination choice: one persisted route record per requestId,
//! the original queue received inside the queue critical section, the
//! busy-reply destination recorded without queueing or steering, and
//! storage/rewind/paused rules kept on the original path (§3.4; task 29).

pub(crate) mod conflicts;
pub(crate) mod cross_writes;
pub mod dependencies;
pub mod development;
pub(crate) mod driver;
pub(crate) mod evidence;
pub(crate) mod gates;
pub(crate) mod inbox;
pub(crate) mod legacy;
pub(crate) mod lifecycle;
pub mod model;
pub(crate) mod reply;
pub(crate) mod review;
pub(crate) mod review_input;
pub(crate) mod routing;
pub(crate) mod runtime;
pub mod snapshot;
pub mod store;
pub(crate) mod timeline;
pub mod tools;
pub(crate) mod writes;
