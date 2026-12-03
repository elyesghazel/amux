# amux v2 progress

Step log for [v2-plan.md](v2-plan.md) / [v2-daemon.md](v2-daemon.md). Newest state at the top of each row.

| Step | State | Evidence | Next |
|---|---|---|---|
| Docs committed | done | `a11604d docs(amux): add v2 plan` | - |
| Phase 2b spike: stream-json permissions | done | `--permission-prompt-tool stdio` gives `can_use_tool` control requests, answered with `control_response`; transcript in `docs/spikes/` | use it in phase 2b |
| Migration step 1: extract `Server` in-process (#1) | done | `ef30d98`; build/clippy/fmt clean, `cargo test` 6 passed, grep check empty, live tmux run: typing, split, `amux spawn` sub-agent + `amux ls` over IPC | - |
| GitHub tracking | done | milestones per phase, issues #1-#49, pinned roadmap #50 | close issues with evidence |
| Migration step 2: view state to client (#2) | done | `4e69918`; `Pane` renamed `Session`, no `scroll` on it, no `active`/`zoom` on `Server`; build/clippy/fmt clean, `cargo test` 8 passed; live run: split, zoom, scroll mode in one pane while the other stays live | - |
| Migration step 3: channel boundary (#3) | done | `95a3864`; server thread + `proto::{ClientMsg, ServerMsg}`, client `PaneView` parsers; build/clippy/fmt clean, `cargo test` 9 passed incl. server-vs-client `contents()` test across a resize; live run: split, IPC spawn/ls/read, zoom, scroll, notify ring. Agent `read` now returns the live screen regardless of TUI scroll | - |
| Migration step 4: `amux serve`, auto-start, detach (#4) | done | `e17b3c9`; unix socket per env (0700, SO_PEERCRED), first byte `{` = legacy line JSON, `G` = WebSocket (blocking tungstenite), binary pty frames, attach snapshot with up to 2000 scrollback rows; `cargo test` 12 passed, clippy/fmt clean. Live: `amux` auto-started `amux serve --env t`; `top` survived `kill -9` of the TUI and was restored and still updating after reattach; scrollback intact; `amux ls` from a plain shell; `ctrl+b d` detaches; `kill-server` stops the daemon and removes the socket. Not verified here: a real Claude session across reattach | step 5 (#5) |
