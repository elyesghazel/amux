# perch v2 progress

Step log for [v2-plan.md](v2-plan.md) / [v2-daemon.md](v2-daemon.md). Newest state at the top of each row.

| Step | State | Evidence | Next |
|---|---|---|---|
| Docs committed | done | `a11604d docs(amux): add v2 plan` | - |
| Phase 2b spike: stream-json permissions | done | `--permission-prompt-tool stdio` gives `can_use_tool` control requests, answered with `control_response`; transcript in `docs/spikes/` | use it in phase 2b |
| Migration step 1: extract `Server` in-process (#1) | done | `ef30d98`; build/clippy/fmt clean, `cargo test` 6 passed, grep check empty, live tmux run: typing, split, `perch spawn` sub-agent + `perch ls` over IPC | - |
| GitHub tracking | done | milestones per phase, issues #1-#49, pinned roadmap #50 | close issues with evidence |
| Migration step 2: view state to client (#2) | done | `4e69918`; `Pane` renamed `Session`, no `scroll` on it, no `active`/`zoom` on `Server`; build/clippy/fmt clean, `cargo test` 8 passed; live run: split, zoom, scroll mode in one pane while the other stays live | - |
| Migration step 3: channel boundary (#3) | done | `95a3864`; server thread + `proto::{ClientMsg, ServerMsg}`, client `PaneView` parsers; build/clippy/fmt clean, `cargo test` 9 passed incl. server-vs-client `contents()` test across a resize; live run: split, IPC spawn/ls/read, zoom, scroll, notify ring. Agent `read` now returns the live screen regardless of TUI scroll | - |
| Migration step 4: `perch serve`, auto-start, detach (#4) | done | `e17b3c9`; unix socket per env (0700, SO_PEERCRED), first byte `{` = legacy line JSON, `G` = WebSocket (blocking tungstenite), binary pty frames, attach snapshot with up to 2000 scrollback rows; `cargo test` 12 passed, clippy/fmt clean. Live: `perch` auto-started `perch serve --env t`; `top` survived `kill -9` of the TUI and was restored and still updating after reattach; scrollback intact; `perch ls` from a plain shell; `ctrl+b d` detaches; `kill-server` stops the daemon and removes the socket. Not verified here: a real Claude session across reattach | - |
| Migration step 5: replay + backpressure (#5) | done | `fa42517`; offsets, epochs, 1 MiB replay ring, bounded client queues, auto-reconnect; flood check with two TUIs, second SIGSTOPped 60 s: daemon RSS flat at ~32 MB, first client kept working, second resynced and updated after SIGCONT. Unresponsive-client cutoff measured ~32 s vs 30 s target | - |
| systemd user unit (#8) | done | `aca8533`; `systemd-analyze --user verify` clean; agent spawned from a scope that then ended kept running in the service daemon (Linger=yes) | - |
| notify.command with no client (#11) | done | `4db2d2c`; ring with no TUI attached ran the command with PERCH_TITLE/MESSAGE/PANE/RING_KIND in env; `$(touch ...)` in a message stayed literal | - |
| Auth library for #7 | done (not wired) | `abc5105`; pairing codes, hashed 256-bit device tokens, Origin/Host/scope checks, 28 unit tests | wire into TCP listener, security review |
| Rename amux -> perch (#54) | done | `a6d6da8`, `7998be5`; crate `perch-cli`, binary `perch`, `PERCH_*` env with `AMUX_*` fallback, legacy `~/.config/amux` read with a one-time hint; `cargo test` 40 passed; live: sidebar `perch`, socket `$XDG_RUNTIME_DIR/perch/<env>.sock`, sub-agent spawn, detach, `perch ls`, `kill-server` | - |
| Migration step 6: size owner + shared ring ack (#6) | done | `41900fb`; most recently active client owns the pty size, 300 ms debounce, non-owners clip/pad, `ack_ring` only from a focused client clears for all; `cargo test` 46 passed; live with TUIs at 200x50 and 80x24: typing in A -> B sees `A=170x47`, typing in B -> A sees `B=50x21` padded | Phase 1 done; Phase 2: wire #7 + security review |
| Per-pane tokens (#12) | done, security review pending | `7989a85`; random 256-bit `PERCH_PANE_TOKEN` per pane, a `from` claim needs that pane's token (constant-time), `from: None` stays the local user; `cargo test` 54 passed; live: spawn/ls from a pane ok, bogus token and missing token rejected, MCP with bogus token rejected | Codex review together with #7 |

**Phase 1 (daemon + detach): done** except one check not run here: a real Claude session across a reattach.
