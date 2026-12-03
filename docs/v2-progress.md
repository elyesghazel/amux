# amux v2 progress

Step log for [v2-plan.md](v2-plan.md) / [v2-daemon.md](v2-daemon.md). Newest state at the top of each row.

| Step | State | Evidence | Next |
|---|---|---|---|
| Docs committed | done | `a11604d docs(amux): add v2 plan` | - |
| Phase 2b spike: stream-json permissions | done | `--permission-prompt-tool stdio` gives `can_use_tool` control requests, answered with `control_response`; transcript in `docs/spikes/` | use it in phase 2b |
| Migration step 1: extract `Server` in-process (#1) | done | `ef30d98`; build/clippy/fmt clean, `cargo test` 6 passed, grep check empty, live tmux run: typing, split, `amux spawn` sub-agent + `amux ls` over IPC | step 2 (#2) |
