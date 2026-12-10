# Using Antigravity in Holt (experimental)

Holt can drive the Antigravity agent (`agy`) alongside its built-in Holt
Agent. The external agent keeps its own prompt, reasoning loop, native
tools, and account models; Holt keeps the workspace, approvals,
transcript, and recovery. This is an experimental feature: enable it
explicitly in **Settings → Agents**. Until you do, nothing changes.

## Setup

1. Open **Settings → Agents** and turn on **Antigravity (experimental)**.
2. Install the runtime:
   - **Install runtime** downloads Google's signed release into Holt's
     managed store (any platform Holt ships on), or
   - point an instance at an existing compatible `agy` (≥ 1.5.22) via
     PATH or a custom binary path in the instance settings.
3. **Add instance** for each account you want (personal and work
   accounts can coexist). Choose a sign-in method:
   - Google account (browser sign-in, opened for you),
   - Gemini Enterprise (browser sign-in, with project/location),
   - Gemini API key (paste a key; stored per instance, never shown
     in chat or settings files),
   - Agent Platform / Vertex AI (project + location; uses your
     Application Default Credentials).
4. Pick a model for the instance (it lists only what your account
   actually offers, with its thinking levels).

Each instance has its own profile and credentials: signing in, out, or
refreshing one never touches another — or your standalone Antigravity
app/CLI login.

## Switching agents mid-conversation

The composer model picker has an agent rail at the top: **Holt Agent**
or any configured Antigravity instance (badged *Experimental*). Picking
an instance applies from your next message; a reply already in flight
finishes on the agent that started it, and queued messages keep the
agent they were sent with. The transcript, files, Plan/Goal state, and
History carry over — the new agent receives a handoff (summary + recent
messages + current plan/goal), and a "Switched to Antigravity" notice
marks the new segment. Switching back works the same way; the previous
agent's private thinking is never replayed.

Notes:

- External chats support **Confirm changes** and **Full access**
  permission modes only (no Auto review). If a chat is on Auto review,
  change the mode first; likewise exit Provider Mode before switching.
- Model changes within one instance keep the same conversation
  segment; switching instance or back to Holt starts a new one.

## What's available in an Antigravity chat

- Native file/shell tools, gated by the same Holt approvals as built-in
  tools (Allow / Always allow / Deny with a note), plus exact file
  tracking for rewind.
- Holt tools over the built-in bridge: web search/fetch, todo, current
  time, background processes, questions, routine creation, delegation
  to subagents/workflows (subtasks inherit the same instance and
  model), and your configured MCP servers — all through Holt's
  permission gate.
- `/plan` and `/goal` are Holt's (planning turns can't modify files;
  goal verification checks the work each round).
- Routines created from an Antigravity chat inherit its instance and
  model; each fire runs independently and fails visibly — never on a
  substitute model — if the instance or model is gone.

## Rewind

Rewinding a message restores files from both Holt and Antigravity
turns — or refuses everything. If Holt cannot prove a native turn
finished cleanly and recorded every change (still-running background
work, an unrecorded write, a file edited since), the rewind is refused
whole with the reason, rather than partially restoring. The usual
limits apply: Git workspaces only, ignored or very large files aren't
covered, and nothing outside the workspace is rolled back.

## Usage display

When the runtime reports context occupancy, the composer ring shows
it. Token/cost totals are only shown when the runtime actually reports
them — Holt never invents numbers for external turns.

## Troubleshooting

- **"instance is not available"** — the instance is disabled, signed
  out, or the runtime is missing. Open Settings → Agents for the
  instance's state, then sign in, refresh models, or install/update
  the runtime.
- **"model is no longer offered"** — your account's catalog changed.
  Refresh models, then pick a current one; the chat keeps its old
  selection until you do.
- **Sign-in browser didn't finish** — use the callback field in the
  instance's Authenticate form: finish the sign-in in the browser,
  copy the full `http://localhost:…/auth/callback?…` address, and
  submit it.
- **Rewind refused** — read the reason: stop still-running background
  work, remove unrecorded files, or undo manual edits to files the
  rewound turns touched, then re-plan the rewind.
