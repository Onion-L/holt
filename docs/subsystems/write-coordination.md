# Write coordination

One coordinator for every executor that changes a file in a workspace — a
main chat's Turn, a subagent child, a task run, and the user in the built-in
editor — so two of them can write at once without one overwriting the
other's newer bytes, every change and command keeps its own evidence,
overlapping requirements park on the user's ruling, and an undo that would
erase someone else's work is refused before anything is written.

Not here: the permission gate a mutating call passes first (see
permission-gate), the Turn change set and the diff views built on it (see
workspace-git), the task records whose writes are attributed and the
controls a ruling arrives through (see task-orchestration), and the on-disk
layout of the evidence and the conflict ledger (see persistence).

## Responsibilities and sources of truth

| Part | Responsibility | Source |
| --- | --- | --- |
| Write guard | A known-path change (`write`, `edit`, an editor save, save-as, create, rename, move, trash) takes, in this order, the workspace's SHARED permit, the path lock, the version check, the write, and its record — all inside one critical section that never waits on a user or a model. A workspace is the checkout's canonical root (two environments in one checkout share it; a session worktree is its own) or, without Git, the canonical directory. A read registers the content version the conversation saw; before the write the version is re-read under the lock — a changed file refuses with the diff of the disk against what was read, a new file must still be absent, and an existing file with no read version asks for a read wherever the workspace is shared (a conversation alone in its workspace keeps the tool's ordinary behavior). Symlinks, permissions, and the atomic replace stay the tool's own | [`writes.rs`](../../crates/engine/src/orchestration/writes.rs) (`WriteCoordinator`, `WriteGuard`, `write_intent`, `editor_write`, `WriteRefusal`), [`tools.rs`](../../crates/engine/src/tools.rs) (`guard_read`, `guard_write`), [`rpc/workspace.rs`](../../crates/engine/src/rpc/workspace.rs) |
| Command windows | A call whose write set cannot be known ahead — bash, an MCP tool — runs inside the workspace's EXCLUSIVE permit: no known-path write and no second window lands while it runs, while reads, chat, and other workspaces continue. The window opens with the versions of every path the conversation had read or wrote under the workspace and closes by recording the ones that moved — a failed command's partial writes included — refreshing the writer's OWN registrations; every other conversation's read stands stale. A task that waits for a window is shown waiting on the file guard. Dropping the call (a cancel, a queued command withdrawn) releases everything it held. The exclusive permit also covers both Git snapshots and checkpoint registration, so a waiting command cannot take credit for the preceding writer's changes | [`writes.rs`](../../crates/engine/src/orchestration/writes.rs) (`open_command_window`, `CommandWindow`, `WaitHook`), [`tools.rs`](../../crates/engine/src/tools.rs) (`guard_command`), [`agent.rs`](../../crates/engine/src/agent.rs) (`assemble_main_context`) |
| Evidence | Each operation's record: the source (task, run, and call; a child or a main chat with its own stamp), the tool, the before and after digests, the paths, and a diff anyone can re-verify — in a Git checkout or a plain folder. Captured under the write guard, so the evidence is that operation's, never a whole-run diff credited to one side. Content and diffs go into a content-addressed object store first, the document of digests and object ids commits after them, and a list never carries a body. A test's verdict is earned: a command's record keeps the command, its exit status, its captured output, and the file versions it ran against, and reads `Passed` only on a clean exit with an attributed source, a complete capture, no gap, and files still at the versions it ran against; a failed command is `Failed`; a truncated capture, a path with no trustworthy before side, a window another conversation also wrote in, an unattributed source, a stale test, or a failed evidence write is `Unverified` — never a pass. A store that cannot be opened evidences nothing and never blocks the work | [`evidence.rs`](../../crates/engine/src/orchestration/evidence.rs) (`OpEvidence`, `EvidenceStore`, `Verdict`, `ops_on`), [`tools.rs`](../../crates/engine/src/tools.rs) (`ChangeAttribution`, `command_outcome`) |
| Overlapping changes | What the version check cannot see — whether a refused write and the change that refused it touch the same lines. A stale whole-file write is refused with the diff and recorded only when it would undo the lines another side changed; a write on different segments is refused with the diff and nothing is recorded (the re-read and the redo the refusal asks for land); an overlapping write — it would rewrite or bring back the other side's lines — is refused with the diff and the conflict's name, both sides, the target, the three versions, and the evidence are recorded, and the executor chooses: a compatible change lands after its re-read, the same change again is FROZEN. Nothing waits inside the write guard: the task parks on the conflict with its slots and every permit given back, and only the user's ruling moves it; a re-read never clears it. A ruling is checked against the latest version before it applies — "take mine" on a file that moved since is void, the record is refreshed, and the user rules again on what is there; a ruling applies once (a replay reports the first outcome, any other answer for a decided conflict is refused); "keep theirs" holds for the rest of the run that was refused. A stop retires the stopped side's conflicts. `RootConflicts::undecided` is the hook the main agent's review (phase 4) reads before the user is asked | [`conflicts.rs`](../../crates/engine/src/orchestration/conflicts.rs) (`classify`, `Intent`, `RootConflicts`, `rule`, `retire_task`), [`tools.rs`](../../crates/engine/src/tools.rs) (`guard_write`) |
| Undo protection | A Turn restore or a rewind puts older bytes back, and its content check only sees the disk — a file that holds exactly what the Turn or the last step left is writable, whoever wrote those bytes in between. The write records answer that as an interval: an undo's own writes on a path bracket everything it would erase, and another writer's change inside that interval refuses the file as MIXED, naming the writer (the coordinator's live log, persisted tool evidence and editor write times); a change before the interval is preserved, one after it moves the disk, which the content check already refuses — the records add the name. The plan and the confirm both read the records; the confirm re-checks under the workspace locks and refuses whole before anything is written, and an open command window is named rather than waited out. A stopped task rolls nothing back, and a restart brings no old plan back | [`cross_writes.rs`](../../crates/engine/src/orchestration/cross_writes.rs) (`CrossIndex`, `Undoer`, `Names`), [`turn_restore.rs`](../../crates/engine/src/turn_restore.rs), [`rewind.rs`](../../crates/engine/src/rewind.rs), [`rpc/undo.rs`](../../crates/engine/src/rpc/undo.rs), [`rpc/git_surface.rs`](../../crates/engine/src/rpc/git_surface.rs) (`restore_turn_changes`), UI [`rewind.rs`](../../crates/ui/src/rewind.rs), [`right_pane.rs`](../../crates/ui/src/shell/right_pane.rs) |

## Runtime path

1. The permission gate settles the call — approval first, so a wait on the
   user holds no lock and no permit.
2. A known-path change enters the write guard: the workspace's shared
   permit, the path lock, the version check against the conversation's
   registered read. Current content: the write lands, its record and its
   evidence are appended, and the caller's own read version moves to what
   it wrote. Moved content: the refusal returns the diff, the overlap rule
   decides whether a conflict is recorded, and nothing moves.
3. A command opens a command window instead: the exclusive permit, the
   call, then the versions that moved are recorded and its evidence written
   with the verdict the outcome earned.
4. A refused overlapping write parks the task: its record moves to
   `Waiting` with the `Conflict` reason, its slots go back, and the root's
   task-list frame carries the conflict as a decision card. The ruling
   (`CommandChatTask` `resolveConflict`) re-checks the file under the
   write locks and either applies the refused change onto the current
   content, keeps the other side's change for the rest of the run, or is
   voided by a file that moved again.
5. An undo plans: every path of the cut is read against the records for
   another writer's change inside the interval. A clean plan confirms under
   the workspace locks, re-checks, and applies; a crossed one refuses
   whole, naming the task or chat and the file, with nothing deleted.

## Constraints, state, and failure behavior

- **Nothing waits on a user or a model inside the guard.** The gate runs
  before the permit is taken, a conflict parks after the write was refused
  and every lock released, and an undo that finds an open command window
  waits a bounded moment for a short one and then refuses naming the
  holder.
- **Editor writes survive restart.** While holding the path lock,
  each built-in editor operation that changed the bytes appends and syncs
  its start and finish times under `editor-writes/<SHA-256 of canonical path>`.
  An undo window overlapping the save is protected even if a Turn froze
  the new bytes before the editor finished registering them. This
  device-local record contains no paths or contents. The editor belongs to
  the workspace, so deleting a chat does not remove its records. A failed
  append is logged and leaves only the live record for that change.
- **Command failures never count as passes.** Only the final status line
  supplied by the shell tool can give a failed call a nonzero exit code.
  A missing code or a zero in an error is unverified.
- **Out of reach, by construction**: an edit made outside the process (an
  external editor, a detached background process) takes no lock and leaves
  no record. The version check still refuses the stale write and the
  content check still refuses the undo — nothing names who moved the file.
  A remote side effect of a command is not isolated either; a window
  promises only what this process writes.
- **The protection never depends on the disk.** A conflict ledger that
  cannot be opened is kept in memory alone; an evidence store that cannot
  be opened evidences nothing. In both cases the write still goes through
  the guard — what is lost is the record, never the refusal.
- **Error kinds a client can branch on**: a stale version, a new file that
  exists, and an overlapping change are the tool's own error results,
  worded for the executor that must re-read (the diff of the disk against
  what it read). An undo reports per file: `TurnRestoreRefusal::MixedWrites`
  on a restore, `RewindConflictReason::Changed` with the writer named on a
  rewind confirm; a mixed refusal is never partially applied. A ruling on
  a decided conflict or a voided "take mine" is a plain failure carrying
  the ledger's reason, and so is one that finds the workspace busy — it
  names the holder and changes nothing.
- **Attribution is per operation.** The record names the writer — a task
  with its root and run, a subagent child with its parent, a main chat —
  and the call; two tasks editing one file in turn are each verifiable
  alone.

## Verification

```sh
cargo test -p holt-engine --lib orchestration_path_guard
cargo test -p holt-engine --lib orchestration_command_guard
cargo test -p holt-engine --lib orchestration_evidence
cargo test -p holt-engine --lib orchestration_conflicts
cargo test -p holt-engine --test all orchestration_restore
cargo test -p holt-engine --test all orchestration_conflicts
cargo test -p holt-engine --test all turn_change_set_rpc
cargo test -p holt-ui orchestration_restore
```

The unit suites drive the coordinator directly: two environments editing
different segments of one file keep both after the second re-reads; an
external change is never overwritten; different files enter the write
window together; path aliases are one key; a concurrent creation keeps the
first file; a checkout is one workspace and a plain folder is its own;
waiting for an approval holds no lock; an editor save shares the window;
an unread file needs a read where the workspace is shared. A same-workspace
write waits while reads and other workspaces continue; cancelling a queued
or running command releases the permit; a failed command keeps its partial
writes in the record; a waiting task is shown waiting for the file. The
evidence suite checks each of two tasks' edits alone, a locatable write
without Git, and that a failed command, a stale test, an unknown source,
and a failed write never pass. A command waiting for another writer never attributes that writer’s delta to itself. The conflict suite runs each disputed change
in a plain folder and in a checkout: keeping a deleted setting waits for a
ruling while independent work goes on, different segments land after a
re-read, a kept change holds for the rest of the run, a stopped task's
conflict takes no ruling, and a ruling reaches only its own task. The
restore suites run real RPC end to end: a write after the plan refuses the
confirm whole with files, both histories, and the queued message untouched;
a change inside the Turn refuses that file as mixed and still does after a
restart; a stopped task rolls nothing back; and the UI shows the refusal
with the task and the file named.
