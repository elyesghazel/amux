# perch v2 plan

Goal: perch becomes what T3 Code, Orca and herdr are together, in one tool, and not only for code:
it is where all your agents live, whether they write code, notes, reports or run on a schedule. Agents run on a server
(`perch serve`), keep running when every client is gone, and you drive them from a terminal on
Arch, a desktop app on Windows/Arch, or a phone browser.

## Decisions

- **perch v2, same repo.** The pty, rings, presets and MCP agent tools stay; the single process gets
  cut into a daemon and clients.
- **Remote first.** The main setup is the daemon on the VPS, reached over Tailscale. Local use is
  the same daemon on 127.0.0.1 / a unix socket, started automatically.
- **Clients, in build order:** the existing ratatui TUI, a web UI served by the daemon
  (React + xterm.js, works on the phone), then a Tauri 2 shell around that same web UI for Windows
  and Arch. One frontend codebase, two ways to open it.
- **General core, code as a layer.** A workspace is any folder: a repo, a notes/vault folder, `~`.
  Agents, panes, sub-agents, the inbox, the phone and the server work the same everywhere.
  Worktrees, diffs, the merge queue and port isolation only show up when the folder is a git repo.
- **Look:** sleek desktop app in the direction of Orca, not a TUI look. Sans UI font for chrome and
  chat, mono only in terminals, code and paths. Layered dark greys, soft radius, hairline borders,
  one muted accent. Themes as JSON files the daemon serves to every client.
- **Logo:** an open ring with a dot (`assets/`). The mark is `#ededed` on dark and `#111112` on light;
  the dot is always amber `#e0b056`, the same amber as the "needs you" ring. `favicon.svg` follows
  `prefers-color-scheme`; `icon-512/192/180/32.png` are for the PWA manifest and the Tauri app.
- **Fits a lot on screen:** UI zoom (`ctrl +/-/0`, like T3 Code), compact / comfortable density,
  and an **Overview** that shows every agent across all workspaces as compact cards (state, last
  message, plan progress, context %), needs-you first, approve inline.

## Lessons from running T3 Code on the VPS

What T3 Code got wrong in practice, and what perch does instead:

| T3 Code problem | perch answer |
|---|---|
| Pairing sessions die after 30 days, the phone just shows "timed out" | Long-lived device tokens that the client refreshes on use, revocable per device (`perch devices`) |
| Apps stop connecting when server and app versions drift | Protocol version in the handshake; the daemon serves the web UI itself, so browser clients always match; Tauri app shows "update needed" instead of failing |
| "Local environment" runs threads on the laptop where nothing is logged in | Environments are explicit and named; the default is the one you picked, never a silent local fallback |
| Thread clutter, no auto-archive | Workspaces idle for N days collapse into an archive group; pinned ones stay |
| Grouped sidebar was the thing he liked in Orca | Sidebar groups by project (repo), then workspace, then the sub-agent tree |

## Architecture

Full design with file-level cuts, protocol and risks: [v2-daemon.md](v2-daemon.md). The short version:

```
 VPS                                              clients
 ┌──────────────────────────────────────┐
 │ perch serve  (one actor, tokio)       │ unix socket ── TUI on the VPS, CLI, hooks, MCP
 │  sessions: pty + vt100 per pane      │
 │  workspaces, layout tree, rings      │ 127.0.0.1:7878 ── tailscale serve (TLS) ──┬─ TUI on PC / Windows
 │  agents (spawn/wait/read/send/close) │                                           ├─ Tauri app
 │  web bundle embedded                 │                                           └─ phone browser
 └──────────────────────────────────────┘
```

- **Raw bytes per pane, emulator on each client.** The daemon streams pty output as binary
  WebSocket frames. The TUI keeps a vt100 parser per pane, the web UI uses xterm.js. The daemon keeps
  its own parser only for attach snapshots, agent `read`, and idle/ring heuristics. Server-side
  ratatui rendering is dropped: xterm.js needs VT bytes anyway, and every scroll or workspace switch
  would round-trip to the VPS.
- **Attach and reconnect:** a snapshot (`state_formatted` + recent scrollback) on attach. Each pane
  counts its bytes (`offset`) and resizes (`epoch`) and keeps a 1 MiB replay ring, so a dropped
  connection resumes from where it stopped.
- **Several clients at once:** the pty size belongs to whichever client typed last (like tmux
  `window-size latest`). A phone that only watches never shrinks your PC's panes.
- **Slow clients** get dropped frames and then a fresh snapshot. The pty reader never waits on a client.
- **Security:** unix socket with a uid check locally. TCP is off unless configured, binds 127.0.0.1,
  and goes out through `tailscale serve` for TLS. Pairing with one-time codes gives revocable device
  tokens. Origin and Host are checked. Per-pane `PERCH_PANE_TOKEN` so an agent can't pretend to be
  another pane.
- **Old hooks keep working:** the socket sniffs the first byte, `{` = legacy line JSON, `G` = WebSocket.
- **No Windows daemon in v2.0.** Windows is a client (TUI over the network, or the Tauri app).
  ConPTY, named pipes and `/proc` replacements come later.

## Repo layout

```
crates/
  perch-core/    pty, vt100 screen, layout tree, agent state + rings, config, worktrees
  perch-proto/   wire messages (serde), protocol version, shared with the TUI client
  perch/         the binary: serve, tui client, cli (spawn/ls/wait/...), mcp, notify
web/            React + Vite + xterm.js frontend, built into the binary (include_dir / rust-embed)
desktop/        Tauri 2 shell that loads web/ and adds environments, tray, native notifications
```

The release workflow keeps shipping static musl binaries; the web bundle is embedded, so
`perch serve` on the VPS is still one file. The Tauri app builds on Windows (MSI) and Arch (AUR /
AppImage) in CI.

## Phases

Each phase ends with yes/no checks. A phase is done when every check has tool proof.

### Phase 1 - daemon + detach (local)

The TUI turns into a client of a local daemon. Nothing visible changes except that panes survive.
Built as migration steps 1-6 in [v2-daemon.md](v2-daemon.md#6-migration-steps), each of which
leaves a working TUI.

- [ ] `perch` with no daemon running starts one and attaches
- [ ] Flood a pane (`cat /dev/urandom | base64`) with a second client SIGSTOPped for 60 s: daemon RSS stays < 200 MB, it resyncs after SIGCONT
- [ ] Close the terminal, run `perch` again: every pane is still there, scrollback intact, claude still working
- [ ] `perch spawn/ls/wait/read/send/close`, `perch notify` and the MCP tools work against the daemon
- [ ] Two TUI clients on the same daemon both see live output
- [ ] Existing tests pass, new tests cover attach snapshot + reconnect

### Phase 2 - remote (`perch serve`) - the first milestone that matters

Agents run on the VPS, every device is a remote control.

- `[server] listen = "127.0.0.1:7878"` behind `tailscale serve` (real TLS, which the iPhone needs
  for notifications and the clipboard); TCP stays off unless configured, never 0.0.0.0
- systemd user unit + linger on the VPS, so the daemon outlives ssh sessions
- `perch pair --label pc` prints a one-time code + QR (5 min, single use); the client trades it for a
  device token stored hashed, `perch devices ls|revoke`
- `perch connect vps` / `perch -e vps` in the TUI client; environments live in
  `~/.config/perch/environments.toml`
- Reconnect after a network drop resumes the stream from the last sequence number, no full redraw
- Rings reach you while no client is attached: `notify.command` hook on the daemon (ntfy, Pushover,
  whatever the user configures; nothing personal baked in)

Checks:
- [ ] From the PC: `perch -e vps`, start claude, close the lid / kill ssh, reattach from the work laptop: the agent kept going
- [ ] A request without a valid token, or with `Origin: https://evil.test`, gets rejected (401/403)
- [ ] `ss -ltnp` on the VPS shows no listener on a public address
- [ ] Pull the network for 30 s mid-output: the client recovers without losing output
- [ ] Codex review of the auth/transport diff (infra rule), findings fixed

### Phase 3 - web UI (phone + browser)

`perch serve` also serves the web frontend at `/`.

- Sidebar: project > workspace > sub-agent tree, state dot per agent (working, needs you, done, idle)
- Panes with xterm.js (WebGL), splits that match the daemon's layout tree, drag to resize
- Inbox: every agent that needs you, with what it asked; answer or approve without opening the pane
- Command palette (`ctrl+k`): new workspace, preset, jump to agent, settings
- Overview of all agents as cards, UI zoom (`ctrl +/-/0`) and a density toggle
- Phone layout: one pane at a time, inbox first, a key bar for esc/tab/ctrl/arrows

Checks:
- [ ] Open the tailnet URL on the iPhone, approve a claude permission prompt from the inbox
- [ ] Same workspace open in the TUI and the browser at once, both live
- [ ] Lighthouse / manual check: usable at 390px width, no horizontal scroll

### Phase 4 - desktop app (Windows + Arch)

Tauri 2 around the web UI. What it adds over a browser tab:

- Several environments side by side (VPS, PC, local), switcher in the sidebar
- Native notifications and a tray icon with the needs-you count
- Shortcuts a browser eats (`ctrl+w`, `ctrl+t`, `ctrl+tab`) go to perch
- Auto-update, and a clear message when the daemon's protocol is newer
- Optional local daemon on Linux; on Windows the app is a client only at first (ConPTY daemon later)

Checks:
- [ ] MSI installs on the Windows work laptop and connects to the VPS
- [ ] Arch build runs on the PC, notification shows when an agent needs input
- [ ] App with an old protocol version shows the update message, does not hang

### Phase 2b - structured agent panes (hybrid)

Two kinds of pane. **Agent panes** drive Claude through its stream-json mode (what the Agent SDK
does underneath, T3 Code uses the SDK) and Codex through `codex app-server`; the daemon stores
their events (SQLite) and clients render chat with tool-call cards and approve/deny buttons.
**Terminal panes** stay raw pty for shells, dev servers, other agents and the real Claude TUI.

- [x] First, 30 min spike: how stream-json mode surfaces permission prompts (control protocol vs `--permission-prompt-tool`), with a transcript as proof

**Spike result (2026-12-03, Claude Code 2.1.332).** Script: [spikes/stream-json-permissions.py](spikes/stream-json-permissions.py),
transcript: [spikes/stream-json-permissions.jsonl](spikes/stream-json-permissions.jsonl). Run as
`claude -p --input-format stream-json --output-format stream-json --verbose --permission-mode default`,
host sends `control_request{subtype:"initialize"}` and then a user message asking for `touch spike-ok.txt`.

| Variant | What happened |
|---|---|
| no extra flag | Tool call denied without asking: `system{subtype:"permission_denied", tool_use_id, message}`, then the denial as the `tool_result`. No prompt reaches the host. |
| `--permission-prompt-tool stdio` | Claude sends `control_request{subtype:"can_use_tool", tool_name, input, description, tool_use_id, blocked_path, permission_suggestions[]}` on stdout and waits. Host answers `control_response{subtype:"success", request_id, response:{behavior:"allow", updatedInput}}`, the tool runs, file created. |
| `--permission-prompts none` | Same as no flag, with a message saying there is no approval surface. |

Decisions for agent panes:

- Use the **control protocol on stdio** (`--permission-prompt-tool stdio`, the same path the Agent SDK uses), not an MCP
  permission tool. No extra server, the prompt arrives in the same ordered stream as the tool call, and the
  pending request is just a `request_id` the daemon holds until a client answers.
- The daemon stores each `can_use_tool` as an inbox item keyed by `request_id` + `tool_use_id`. Clients render
  `tool_name`, `description`, `input` and `blocked_path`; Allow / Deny map to `behavior:"allow"` (echo
  `updatedInput`) / `behavior:"deny"` with a `message`. "Always allow" maps to sending back one of the
  `permission_suggestions` as `updatedPermissions`.
- A pending prompt blocks only that agent. If the daemon restarts while one is open, the Claude process dies with
  it (no fd handoff), so the inbox item is marked lost and the session resumes with `--resume <session_id>`.
- Without the flag a stream-json session never asks, so the daemon must always pass it (or pick
  `--permission-mode` explicitly); never silently fall back to `bypassPermissions`.
- [ ] An approval from the phone reaches a Claude agent pane and the tool runs (proven in headless Chromium at 390 px; a real iPhone is still open)
- [x] Reconnect sends only events after the client's last event id

### Phase 4b - beyond code

- **Scheduled agents:** cron-style agents as workspaces with run history (replaces cron + `claude -p` threads cluttering T3)
- **Preview pane** for what agents produce: HTML, PDF, images, video
- **Files in and out:** drag a file or photo into an agent (also from the phone), download outputs
- **Search** across all agent history

- **Watchers:** a schedule is one kind of trigger; watchers generalise it. Source (GitHub issues,
  PR review comments, CI failures, mail, webhook, schedule, file changes) + filter + action (preset
  and prompt template like `{{issue.title}}`, worktree per item, may spawn sub-agents up to N) +
  gate (auto-start or ask in the inbox) + limits (max concurrent, max cost per item) + result
  (comment, open a PR, notify). Issue text from other people is untrusted input that can steer the
  agent (prompt injection), so the default is allowlisted authors only and "ask me first".
- **Usage-limit resume** (from user feedback): an agent that hits the plan's usage limit is
  parked and resumed automatically when the limit resets.
- **Settle and archive** (like T3 Code): settle = done for now, collapses into a "Settled" group;
  archive = hidden but searchable and restorable; auto-settle/archive after N idle days, pinned
  threads never archived.
- **Memory (optional, off by default):** setup creates a memory folder (one file per fact + an
  index injected into agents). Mode Ask: after a turn with a preference, decision or fact, perch
  suggests "Save to memory?" inline; mode Automatic saves and offers Undo. Memory view to search,
  edit and delete, with the thread each memory came from.
- **Agent profiles:** a permanent agent = a small file (name, avatar, model, instructions, tools,
  optional memory), like `.claude/agents/*.md`. Mentioning it starts a session per thread, stored
  by session id and resumed on the next mention. Identity is permanent, work is per thread.
- **Setup without a terminal:** first-run wizard and settings for remote access (local only /
  Tailscale with detection, login link and automatic `tailscale serve` / own domain), device
  pairing by QR, providers (install check + sign-in by device code for Claude, Codex, ...),
  notifications (built-in Web Push for installed PWAs and desktop; ntfy optional), memory, defaults.
- **@-mentions and rooms** (user feedback on the mockup): `@reviewer` in a chat pulls that
  agent into the thread, its reply shows inline. Rooms are group chats of you + several agents
  that answer when mentioned and hand off to each other. Loop guard: agents talk to each other at
  most N turns without you. The composer only sends messages; navigation lives in `ctrl+k`.
- **Live view and interactive output**: preview tabs that update while an agent builds,
  and agents rendering small interactive widgets inline in the chat.
- **Auto-compact** shown in the context meter, with a marker in the thread when it happens.
- **perch as a remote MCP server** (from user feedback): Claude web / ChatGPT can hand tasks to
  perch and ask for status, without opening the app.

Checks:
- [ ] A scheduled agent runs at its time, its run shows up with output and status
- [ ] Label an issue `agent` in a test repo: a watcher asks in the inbox, on approve an agent works it in a worktree and opens a PR
- [ ] An issue from a non-allowlisted author is ignored
- [ ] A photo sent from the phone arrives in the agent's folder and the agent reads it

### Phase 5 - worktrees + review (Orca parity, git workspaces only)

- New workspace can create a git worktree + branch per task (pick base, auto cleanup on close)
- Diff panel per workspace: files changed, hunks, stage / revert per hunk
- Comment on a diff line and it goes to that agent as a follow-up
- Port + env isolation per worktree: each gets its own `PORT` range and an `.env` overlay, so two
  agents running dev servers or tests don't collide (Orca's known weak spot)

Checks:
- [ ] Two agents in two worktrees run `npm run dev` at the same time without a port clash
- [ ] A diff comment arrives in the agent's pane as a prompt

### Phase 6 - the smart layer

In order of value:

1. **Conflict warning:** two worktrees touch the same file, both workspaces get flagged before merge
2. **Merge queue:** finished sub-agent branches line up; one click (or a merge agent) combines them and runs the tests
3. **Meters per agent:** context %, tokens/cost, time running (from Claude/Codex hooks and transcripts)
4. **Plan panel:** the agent's todo list from its transcript next to the pane
5. **Port previews:** `localhost:5173` in a pane on the VPS opens as a proxied preview tab on the client
6. **Task board:** write tasks, fan them out, cards move with agent state
7. **Checkpoints:** snapshot per agent turn (git stash / worktree commit), roll back one turn
8. **Search across all agent sessions** (transcripts + pane text)

### Phase 7 - launch

Only once phases 1-3 are solid, so everything shown is real.

- **Landing page:** static, published from the repo, English. Hero with a real screen recording loop,
  a one-line pitch, the install command, 3-4 feature blocks (rings + inbox, phone, rooms/@-mentions,
  watchers), downloads for Linux and Windows, GitHub link.
- **Demo recordings:** real footage of the desktop, web and phone clients, no mock data.
- **Promo video:** 30-45 s vertical, English, built in Remotion. Founder voice, a number hook,
  "every agent app does X, except this one", a voiced objection, the demo, a joke beat, the honest
  current state, and a CTA (star it / comment what it must do). Monochrome with the amber accent,
  word-by-word kinetic type, flash cuts on the beat.
- **Name check:** done. The old name was taken by other agent tools, so the project is now perch
  (#54).

Checks:
- [ ] Landing page live, install command on it works on a fresh machine
- [ ] Recordings show the real desktop, web and phone clients
- [ ] Promo video rendered and approved
- [ ] Name decided

## Out of scope for now

- Accounts, teams, sharing with other people
- Hosting a relay service (Tailscale covers remote access)
- Running agents natively on Windows (client only until phase 4 is solid)
