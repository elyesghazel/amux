//! Agents driving perch: spawning visible sub-agents, listing them, reading
//! their screens and replies, typing into them, closing them. Reached through
//! the control socket (`perch spawn/ls/read/send/close` and the `perch mcp` tools).

use serde_json::{Value, json};

use super::state::Server;
use crate::layout::{PaneId, Split, inner};
use crate::proto::{AgentState, PaneToken, Request, SpawnReq};

fn err(msg: impl Into<String>) -> Value {
    json!({ "ok": false, "error": msg.into() })
}

impl Server {
    pub fn request(&mut self, req: Request) -> Value {
        let (from, token) = match &req {
            Request::Spawn(s) => (s.from, s.token.as_ref()),
            Request::Read { from, token, .. }
            | Request::Send { from, token, .. }
            | Request::Close { from, token, .. } => (*from, token.as_ref()),
            Request::KillServer
            | Request::Notify(_)
            | Request::List
            | Request::Presets
            | Request::Pair { .. }
            | Request::Devices
            | Request::Revoke { .. }
            | Request::Connector { .. }
            | Request::RemoteStatus
            | Request::RemoteSet { .. }
            | Request::AgentsPurge { .. }
            | Request::ScheduleList
            | Request::WatcherGet { .. }
            | Request::WatcherItemGet { .. }
            | Request::WatcherSave { .. }
            | Request::WatcherEnable { .. }
            | Request::WatcherDelete { .. }
            | Request::WatcherPoll { .. }
            | Request::WatcherDecide { .. }
            | Request::WatcherDraft { .. }
            | Request::ScheduleSave { .. }
            | Request::ScheduleDelete { .. }
            | Request::ScheduleRun { .. }
            | Request::ScheduleGet { .. }
            | Request::ScheduleEnable { .. }
            | Request::NewWorktree { .. }
            | Request::Worktrees
            | Request::WorktreeConflicts
            | Request::WorkspaceDiff { .. }
            | Request::DiffHunk { .. }
            | Request::DiffComment { .. }
            | Request::WorkspaceGit { .. }
            | Request::WorkspaceCommit { .. }
            | Request::WorkspacePush { .. }
            | Request::WorkspacePr { .. }
            | Request::WorkspacePrCreate { .. }
            | Request::WorktreeInfo { .. }
            | Request::CloseWorkspace { .. }
            | Request::Search(_)
            | Request::HistoryExport(_)
            | Request::SetupStatus
            | Request::SetupDefaults { .. }
            | Request::Providers
            | Request::ProviderSet { .. }
            | Request::ProviderAccountAdd { .. }
            | Request::Mcp
            | Request::McpSet { .. }
            | Request::McpRemove { .. }
            | Request::SkillSet { .. }
            | Request::ProviderSuggest
            | Request::ProviderInstall { .. }
            | Request::DictationSetup
            | Request::DictationInstall { .. }
            | Request::DictationCancel
            | Request::DictationRemove { .. }
            | Request::NotifyStatus
            | Request::PushSubscribe { .. }
            | Request::PushUnsubscribe { .. }
            | Request::NtfySet { .. }
            | Request::NotifyTest
            | Request::ProfileMention { .. }
            | Request::Memory(_)
            | Request::RoomSay { .. }
            | Request::Profiles
            | Request::PanePorts { .. }
            | Request::AgentCommands { .. }
            | Request::AgentFiles { .. }
            | Request::ChatToWorkspace { .. } => (None, None),
        };
        if let Err(e) = self.verify_caller(from, token) {
            return err(e);
        }
        // A notify that names a pane sets its ring, state and reply, which its
        // parent reads: only that pane may send it.
        if let Request::Notify(m) = &req
            && let Some(pane) = m.pane
            && let Err(e) = self.verify_caller(Some(pane), m.token.as_ref())
        {
            return err(format!("notify for pane {pane} refused: {e}"));
        }
        match req {
            Request::KillServer => err("use perch kill-server to stop the daemon"),
            Request::Pair { .. }
            | Request::Devices
            | Request::Revoke { .. }
            | Request::Connector { .. }
            | Request::RemoteStatus
            | Request::RemoteSet { .. } => {
                err("pairing and devices are managed over the local control socket")
            }
            Request::Notify(m) => {
                self.notify(m);
                json!({ "ok": true })
            }
            req @ (Request::WatcherGet { .. }
            | Request::WatcherItemGet { .. }
            | Request::WatcherSave { .. }
            | Request::WatcherEnable { .. }
            | Request::WatcherDelete { .. }
            | Request::WatcherPoll { .. }
            | Request::WatcherDecide { .. }
            | Request::WatcherDraft { .. }) => self.watcher_request(req),
            Request::ScheduleList => json!({ "ok": true, "schedules": self.schedule_metas() }),
            Request::ScheduleGet { id } => {
                match self
                    .schedule_metas()
                    .into_iter()
                    .find(|m| m.spec.id == Some(id))
                {
                    Some(schedule) => json!({ "ok": true, "schedule": schedule }),
                    None => err(format!("no schedule {id}")),
                }
            }
            Request::ScheduleSave { schedule } => match self.schedule_save(schedule) {
                Ok(schedule) => json!({ "ok": true, "schedule": schedule }),
                Err(e) => err(e),
            },
            Request::ScheduleDelete { id, rev } => match self.schedule_delete(id, rev) {
                Ok(()) => json!({ "ok": true }),
                Err(e) => err(e),
            },
            Request::ScheduleRun { id, rev } => match self.schedule_run_now(id, rev) {
                Ok(run) => json!({ "ok": true, "run": run }),
                Err(e) => err(e),
            },
            Request::ScheduleEnable { id, enabled, rev } => {
                match self.schedule_enable(id, enabled, rev) {
                    Ok(schedule) => json!({ "ok": true, "schedule": schedule }),
                    Err(e) => err(e),
                }
            }
            Request::AgentsPurge { pane, all } => match (pane, all) {
                (Some(pane), false) => self.agents_purge(Some(pane)).unwrap_or_else(err),
                (None, true) => self.agents_purge(None).unwrap_or_else(err),
                _ => err("name one agent pane or all"),
            },
            // Answered by a worker thread (`Server::answer`).
            Request::NewWorktree { .. }
            | Request::CloseWorkspace { .. }
            | Request::WorktreeConflicts
            | Request::WorkspaceDiff { .. }
            | Request::DiffHunk { .. }
            | Request::WorkspaceGit { .. }
            | Request::WorkspaceCommit { .. }
            | Request::WorkspacePush { .. }
            | Request::WorkspacePr { .. }
            | Request::WorkspacePrCreate { .. }
            | Request::AgentFiles { .. } => err("worktree requests go through Server::answer"),
            Request::AgentCommands { pane } => self.agent_commands(pane),
            Request::DiffComment {
                ws,
                path,
                line,
                quote,
                text,
                pane,
            } => self
                .diff_comment(ws, &path, line, &quote, &text, pane)
                .unwrap_or_else(err),
            Request::Worktrees => self.worktrees_json(),
            Request::WorktreeInfo { pane } => self.worktree_info(pane),
            Request::List => {
                let panes: Vec<Value> = self
                    .all_panes()
                    .into_iter()
                    .map(|id| self.pane_json(id))
                    .collect();
                json!({ "ok": true, "panes": panes })
            }
            Request::Search(search) => self.search(search),
            Request::HistoryExport(_) => err(super::history::LOCAL_ONLY),
            Request::ProfileMention {
                thread,
                handle,
                text,
            } => match self.profile_mention(thread, handle, &text) {
                Ok(pane) => json!({
                    "ok": true,
                    "pane": self.pane_json(pane),
                    "profile": self.panes[&pane].agent.as_ref().and_then(|a| a.profile_meta.as_ref()),
                }),
                Err(error) => err(error),
            },
            Request::Memory(_) => err("agent memory requires an attached client"),
            Request::PanePorts { pane } => {
                let Some(session) = self.panes.get(&pane) else {
                    return err(format!("no pane {pane}"));
                };
                let pid = session.pid().filter(|_| session.exited.is_none());
                let (Some(cap), Some(pid)) = (session.preview.as_ref(), pid) else {
                    return json!({ "ok": true, "base": null, "ports": [] });
                };
                json!({
                    "ok": true,
                    "base": super::ports::base(cap),
                    "ports": super::ports::listening(pid),
                })
            }
            Request::RoomSay {
                thread,
                handles,
                text,
            } => match self.room_say(thread, &handles, &text) {
                Ok(panes) => json!({ "ok": true, "panes": panes }),
                Err(error) => err(error),
            },
            Request::Profiles => json!({ "ok": true, "profiles": self.profile_list() }),
            Request::SetupStatus => err("setup requires an attached client"),
            Request::SetupDefaults {
                preset,
                model,
                mode,
            } => match self.setup_defaults(&preset, model, mode) {
                Ok(()) => json!({ "ok": true, "default": preset }),
                Err(e) => err(format!("{e:#}")),
            },
            Request::Providers => err("providers requires an attached client"),
            Request::DictationSetup
            | Request::DictationInstall { .. }
            | Request::DictationCancel
            | Request::DictationRemove { .. } => {
                err("installing dictation requires an attached client")
            }
            Request::ProviderSuggest | Request::ProviderInstall { .. } => {
                err("installing providers requires an attached client")
            }
            Request::ProviderSet { preset, change } => match self.provider_set(&preset, change) {
                Ok(()) => json!({ "ok": true }),
                Err(e) => err(format!("{e:#}")),
            },
            Request::Mcp => self.mcp_status(),
            Request::McpSet { name, change } => match self.mcp_set(&name, change) {
                Ok(()) => json!({ "ok": true }),
                Err(e) => err(format!("{e:#}")),
            },
            Request::McpRemove { name } => match self.mcp_remove(&name) {
                Ok(()) => json!({ "ok": true }),
                Err(e) => err(format!("{e:#}")),
            },
            Request::SkillSet { name, hidden } => match self.skill_set(&name, hidden) {
                Ok(()) => json!({ "ok": true }),
                Err(e) => err(format!("{e:#}")),
            },
            Request::ProviderAccountAdd { from, name } => {
                match self.provider_account_add(&from, &name) {
                    Ok(preset) => json!({ "ok": true, "preset": preset }),
                    Err(e) => err(format!("{e:#}")),
                }
            }
            req @ (Request::NotifyStatus
            | Request::PushSubscribe { .. }
            | Request::PushUnsubscribe { .. }
            | Request::NtfySet { .. }
            | Request::NotifyTest) => self.notify_request(req, None),
            Request::Presets => {
                let presets: Vec<Value> = self
                    .cfg
                    .presets
                    .iter()
                    .filter(|p| !p.disabled)
                    .map(|p| {
                        json!({
                            "name": p.name,
                            "command": p.command,
                            "agent": p.agent,
                            "permission_mode": p.permission_mode,
                        })
                    })
                    .collect();
                json!({ "ok": true, "presets": presets, "default": self.cfg.default_preset })
            }
            Request::ChatToWorkspace { path, dest, check } => {
                match self.chat_to_workspace(&path, &dest, check) {
                    Ok(path) => json!({ "ok": true, "path": path }),
                    Err(e) => err(e),
                }
            }
            Request::Spawn(s) => {
                let focus = s.focus;
                match self.spawn_agent(s, self.active_workspace()) {
                    Ok((id, workspace)) => {
                        self.spawned(id, workspace, focus, true);
                        json!({ "ok": true, "pane": self.pane_json(id) })
                    }
                    Err(e) => err(e),
                }
            }
            Request::Read {
                from, pane, lines, ..
            } => {
                if let Err(e) = self.may_control(from, pane) {
                    return err(e);
                }
                let p = &self.panes[&pane];
                json!({
                    "ok": true,
                    "pane": self.pane_json(pane),
                    "reply": p.reply,
                    "screen": p.screen_text(lines.unwrap_or(40).clamp(1, 500)),
                })
            }
            Request::Send {
                from,
                pane,
                text,
                enter,
                in_pane,
                ..
            } => {
                if let Err(e) = self.may_control(from, pane) {
                    return err(e);
                }
                if (in_pane || from.is_some())
                    && let Err(e) = self.check_in_pane_prompt(pane)
                {
                    return err(e);
                }
                if self.panes[&pane].agent.is_some() {
                    // An agent pane takes the text as a prompt.
                    if !enter {
                        return err("agent panes take whole prompts (enter: true)");
                    }
                    return match self.agent_prompt(pane, &text) {
                        Ok(()) => json!({ "ok": true }),
                        Err(e) => err(e),
                    };
                }
                let p = self.panes.get_mut(&pane).unwrap();
                if p.exited.is_some() {
                    return err(format!("pane {pane} has exited"));
                }
                let mut bytes = if p.parser.screen().bracketed_paste() && text.contains('\n') {
                    format!("\x1b[200~{text}\x1b[201~").into_bytes()
                } else {
                    text.replace('\n', "\r").into_bytes()
                };
                if enter {
                    bytes.push(b'\r');
                    // Counts as busy right away, so a wait right after this
                    // doesn't see the previous turn's "done".
                    p.state = AgentState::Working;
                    p.working = true;
                    p.ring = None;
                    p.idle_armed = true;
                }
                p.write(&bytes);
                if enter {
                    self.publish_state();
                }
                json!({ "ok": true })
            }
            Request::Close { from, pane, .. } => {
                if let Err(e) = self.may_control(from, pane) {
                    return err(e);
                }
                if from == Some(pane) {
                    return err("an agent can't close its own pane");
                }
                self.close_pane(pane);
                json!({ "ok": true })
            }
        }
    }

    /// Panes in the layout, then the archived threads: a parent waiting for a
    /// helper that was put aside still finds it.
    fn all_panes(&self) -> Vec<PaneId> {
        let mut archived: Vec<PaneId> = self
            .panes
            .keys()
            .copied()
            .filter(|&id| self.archived(id))
            .collect();
        archived.sort_unstable();
        (0..self.workspaces.len())
            .flat_map(|i| self.ws_panes(i))
            .chain(archived)
            .collect()
    }

    fn pane_json(&self, id: PaneId) -> Value {
        let Some(p) = self.panes.get(&id) else {
            return json!({ "id": id, "state": "gone" });
        };
        let ws = self.ws_of(id);
        json!({
            "id": id,
            "name": p.title(),
            "preset": p.preset,
            "parent": p.parent,
            "workspace": ws.map(|w| self.ws_name(w)),
            "archived": self.archived(id),
            "state": p.state.as_str(),
            "message": p.last_message,
            "exit_code": p.exited,
            "cwd": p.cwd.as_ref().map(|c| c.display().to_string()),
            "has_reply": p.reply.is_some(),
        })
    }

    /// Nesting depth: 0 for panes you started, 1 for agents they spawned, ...
    fn depth(&self, id: PaneId) -> usize {
        let mut d = 0;
        let mut cur = self.panes.get(&id).and_then(|p| p.parent);
        while let Some(c) = cur {
            d += 1;
            cur = self.panes.get(&c).and_then(|p| p.parent);
            if d > 64 {
                break;
            }
        }
        d
    }

    /// Check a request's claim to come from pane `from`.
    ///
    /// Policy for cooperative agents, not a sandbox. Each pane gets a random
    /// PERCH_PANE_TOKEN in its environment and a `from: Some(pane)` claim
    /// counts only with that pane's token, so one pane can't pass itself off
    /// as another (e.g. to control panes it didn't spawn). Limits: any process
    /// in a pane can read its own token and act as that pane, and it can always
    /// send `from: None`, which is the user: the socket is owner-only, so
    /// anything that reaches it already runs as the user. The token stops one
    /// pane impersonating another, not a pane acting as the user.
    fn verify_caller(&self, from: Option<u32>, token: Option<&PaneToken>) -> Result<(), String> {
        let Some(from) = from else { return Ok(()) };
        let Some(token) = token else {
            return Err(format!(
                "request claims pane {from} without a pane token; \
                 update the perch binary that sent it (it must send PERCH_PANE_TOKEN)"
            ));
        };
        let pane = self
            .panes
            .get(&from)
            .filter(|p| p.exited.is_none())
            .ok_or_else(|| format!("pane {from} is unknown or closed"))?;
        if !pane.token.matches(token) {
            return Err(format!("pane token does not match pane {from}"));
        }
        Ok(())
    }

    /// Agents may only touch panes they (or their sub-agents) spawned, unless
    /// agents.control_any is on. Requests from outside any pane are yours.
    fn may_control(&self, from: Option<u32>, target: PaneId) -> Result<(), String> {
        if !self.panes.contains_key(&target) {
            return Err(format!("no pane {target}"));
        }
        let Some(from) = from else { return Ok(()) };
        if self.cfg.agents.control_any || from == target {
            return Ok(());
        }
        let mut cur = self.panes.get(&target).and_then(|p| p.parent);
        let mut hops = 0;
        while let Some(c) = cur {
            if c == from {
                return Ok(());
            }
            cur = self.panes.get(&c).and_then(|p| p.parent);
            hops += 1;
            if hops > 64 {
                break;
            }
        }
        Err(format!(
            "pane {target} was not spawned by you (pane {from}); set agents.control_any to allow"
        ))
    }

    fn spawn_agent(&mut self, req: SpawnReq, active: usize) -> Result<(PaneId, usize), String> {
        let a = self.cfg.agents.clone();
        if !a.enabled {
            return Err("agent tools are off (agents.enabled)".into());
        }
        let from = req.from.filter(|f| self.panes.contains_key(f));
        let live = self
            .panes
            .values()
            .filter(|p| p.parent.is_some() && p.exited.is_none())
            .filter(|p| !p.agent.as_ref().is_some_and(|a| a.links.archived))
            .count();
        if live >= a.max_agents {
            return Err(format!(
                "already {live} spawned agents running (agents.max_agents = {})",
                a.max_agents
            ));
        }
        if let Some(f) = from {
            let d = self.depth(f) + 1;
            if d > a.max_depth {
                return Err(format!(
                    "too deep: this would be nesting level {d} (agents.max_depth = {})",
                    a.max_depth
                ));
            }
        }

        if req
            .cwd
            .as_deref()
            .is_some_and(|c| !std::path::Path::new(c).is_absolute())
        {
            // It would resolve against the daemon's own folder.
            return Err("cwd must be an absolute folder".into());
        }

        let preset = req.preset.clone().unwrap_or_else(|| {
            if req.command.is_some() {
                self.cfg.default_preset.clone()
            } else {
                a.preset.clone()
            }
        });
        let cwd = req
            .cwd
            .as_deref()
            .map(std::path::PathBuf::from)
            .or_else(|| from.and_then(|f| self.panes.get(&f)?.cwd.clone()))
            // An agent pane never falls back to the daemon's folder.
            .or_else(|| {
                (req.command.is_some() || !self.agent_preset(&preset))
                    .then(|| std::env::current_dir().ok())
                    .flatten()
            });

        let base_ws = from.and_then(|f| self.ws_of(f)).unwrap_or(active);
        let own_tab = req.placement.as_deref() == Some("workspace") || self.workspaces.is_empty();
        let target = if own_tab {
            None
        } else {
            self.pick_slot(base_ws)
        };

        // A split into a worktree workspace starts inside its worktree.
        let cwd = match target {
            Some((wi, _, _)) => self.in_worktree(wi, cwd),
            None => cwd,
        };
        let nominal = self.nominal(target.map_or(base_ws, |(wi, _, _)| wi));
        let r = inner(nominal);
        let id = self.spawn_with(
            &preset,
            cwd,
            r.height.max(10),
            r.width.max(20),
            req.task.as_deref(),
            req.command.as_deref(),
            from,
        )?;
        if let Some(p) = self.panes.get_mut(&id) {
            p.label = req.name.clone().filter(|n| !n.trim().is_empty());
        }

        let workspace = match target {
            Some((wi, leaf, split)) => {
                self.workspaces[wi].root.split(leaf, id, split);
                wi
            }
            None => {
                let name = if own_tab {
                    req.name.clone()
                } else {
                    Some(self.overflow_name(base_ws))
                };
                self.add_workspace(id, name, nominal)
            }
        };
        Ok((id, workspace))
    }

    fn overflow_name(&self, base_ws: usize) -> String {
        let base = self.ws_name(base_ws);
        let base = base.strip_suffix(" agents").unwrap_or(&base).to_string();
        format!("{base} agents")
    }

    /// Where a new agent pane goes: split the biggest pane of the caller's
    /// workspace along its long side, or of an overflow workspace with room.
    /// None: open a new overflow workspace.
    fn pick_slot(&self, base_ws: usize) -> Option<(usize, PaneId, Split)> {
        let max = self.cfg.agents.max_per_workspace.max(1);
        let overflow = self.overflow_name(base_ws);
        let candidates = std::iter::once(base_ws).chain((0..self.workspaces.len()).filter(|&i| {
            i != base_ws && self.workspaces[i].name.as_deref() == Some(overflow.as_str())
        }));
        for wi in candidates {
            if self.ws_panes(wi).len() >= max {
                continue;
            }
            let mut rects = vec![];
            let ws = &self.workspaces[wi];
            ws.root.rects(ws.nominal, &mut rects);
            // Cells are about twice as tall as wide, so compare width to 2x height.
            let (leaf, r) = rects
                .into_iter()
                .max_by_key(|(_, r)| u32::from(r.width) * u32::from(r.height) * 2)?;
            let split = if u32::from(r.width) >= u32::from(r.height) * 2 + 8 {
                Split::Horizontal
            } else {
                Split::Vertical
            };
            return Some((wi, leaf, split));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{self, Receiver};

    use super::*;
    use crate::config::Config;
    use crate::server::ServerEvent;
    use crate::server::claude::ClaudeFiles;

    struct Fixture {
        server: Server,
        a: PaneId,
        b: PaneId,
        _events: Receiver<ServerEvent>,
    }

    /// A server with two idle panes, A and B (B spawned by A).
    fn fixture() -> Fixture {
        let (events, rx) = mpsc::sync_channel(1024);
        let missing = std::env::temp_dir().join(format!("perch-token-{}", std::process::id()));
        let claude = ClaudeFiles {
            settings: missing.join("settings.json"),
            mcp: None,
        };
        let mut server = Server::new(
            Config::default(),
            events,
            missing.join("test.sock"),
            "test".into(),
            claude,
        );
        let mut spawn = |parent| {
            server
                .spawn_with("shell", None, 10, 40, None, Some("exec sleep 30"), parent)
                .unwrap()
        };
        let a = spawn(None);
        let b = spawn(Some(a));
        Fixture {
            server,
            a,
            b,
            _events: rx,
        }
    }

    impl Fixture {
        fn token(&self, pane: PaneId) -> Option<PaneToken> {
            Some(self.server.panes[&pane].token.clone())
        }

        fn read(&mut self, from: Option<u32>, token: Option<PaneToken>, pane: PaneId) -> Value {
            self.server.request(Request::Read {
                from,
                token,
                pane,
                lines: Some(1),
            })
        }
    }

    fn error(v: &Value) -> &str {
        assert_eq!(v["ok"], false);
        v["error"].as_str().unwrap()
    }

    #[test]
    fn panes_get_distinct_256_bit_tokens() {
        let f = fixture();
        let (a, b) = (f.token(f.a).unwrap(), f.token(f.b).unwrap());
        assert_eq!(a.expose().len(), 43);
        assert!(!a.matches(&b));
        assert_eq!(format!("{a:?}"), "PaneToken(<redacted>)");
    }

    #[test]
    fn correct_token_is_accepted() {
        let mut f = fixture();
        let token = f.token(f.a);
        assert_eq!(f.read(Some(f.a), token.clone(), f.a)["ok"], true);
        // A controls the pane it spawned.
        assert_eq!(f.read(Some(f.a), token, f.b)["ok"], true);
    }

    #[test]
    fn wrong_token_is_rejected() {
        let mut f = fixture();
        let bogus = Some(PaneToken::new("bogus".into()));
        let v = f.read(Some(f.a), bogus, f.a);
        assert_eq!(error(&v), format!("pane token does not match pane {}", f.a));
    }

    #[test]
    fn another_panes_token_is_rejected() {
        let mut f = fixture();
        // B claims to be A (its parent) with its own token, to read A.
        let v = f.read(Some(f.a), f.token(f.b), f.a);
        assert!(error(&v).contains("does not match"));
        // A's token doesn't make it B either.
        let v = f.read(Some(f.b), f.token(f.a), f.b);
        assert!(error(&v).contains("does not match"));
    }

    #[test]
    fn missing_token_with_from_is_rejected() {
        let mut f = fixture();
        let v = f.read(Some(f.a), None, f.a);
        assert!(error(&v).contains("without a pane token"));
        for req in [
            Request::Spawn(SpawnReq {
                from: Some(f.a),
                command: Some("true".into()),
                ..Default::default()
            }),
            Request::Send {
                from: Some(f.a),
                token: None,
                pane: f.b,
                text: "x".into(),
                enter: false,
                in_pane: false,
            },
            Request::Close {
                from: Some(f.a),
                token: None,
                pane: f.b,
            },
        ] {
            assert!(error(&f.server.request(req)).contains("without a pane token"));
        }
        assert!(f.server.panes.contains_key(&f.b));
    }

    #[test]
    fn unknown_or_closed_pane_is_rejected() {
        let mut f = fixture();
        let token = f.token(f.b);
        if let Some(mut p) = f.server.panes.remove(&f.b) {
            p.kill();
        }
        let v = f.read(Some(f.b), token, f.a);
        assert!(error(&v).contains("unknown or closed"));
        let v = f.read(Some(999), Some(PaneToken::new("x".into())), f.a);
        assert!(error(&v).contains("unknown or closed"));
    }

    #[test]
    fn from_none_is_the_user_and_needs_no_token() {
        let mut f = fixture();
        assert_eq!(f.read(None, None, f.a)["ok"], true);
        assert_eq!(f.read(None, None, f.b)["ok"], true);
        assert_eq!(f.server.request(Request::List)["ok"], true);
    }
}
