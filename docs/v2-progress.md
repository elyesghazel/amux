# amux v2 progress

Step log for [v2-plan.md](v2-plan.md) / [v2-daemon.md](v2-daemon.md). Newest state at the top of each row.

| Step | State | Evidence | Next |
|---|---|---|---|
| Docs committed | done | `dc87880 docs(amux): add v2 plan` | - |
| Phase 2b spike: stream-json permissions | done | `--permission-prompt-tool stdio` gives `can_use_tool` control requests, answered with `control_response`; transcript in `docs/spikes/` | use it in phase 2b |
| Migration step 1: extract `Server` in-process | in progress (Codex) | - | build, test, clippy, grep check, live run |
