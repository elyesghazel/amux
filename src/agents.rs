//! Agents driving amux: spawning visible sub-agents, listing them, reading
//! their screens and replies, typing into them, closing them. Reached through
//! the control socket (`amux spawn/ls/read/send/close` and the `amux mcp` tools).

use serde_json::{Value, json};

use crate::app::{App, Workspace, inner};
use crate::ipc::{Request, SpawnReq};
use crate::layout::{Node, PaneId, Split};
use crate::pane::AgentState;

/// Agent rows shown under one workspace in the sidebar.
pub const MAX_AGENT_ROWS: usize = 8;

fn err(msg: impl Into<String>) -> Value {
    json!({ "ok": false, "error": msg.into() })
}

impl App {
    pub fn request(&mut self, req: Request) -> Value {
        match req {
            Request::Notify(m) => {
                self.notify(m);
                json!({ "ok": true })
            }
            Request::List => {
                let panes: Vec<Value> = self
                    .all_panes()
                    .into_iter()
                    .map(|id| self.pane_json(id))
                    .collect();
                json!({ "ok": true, "panes": panes })
            }
            Request::Spawn(s) => match self.spawn_agent(s) {
                Ok(id) => json!({ "ok": true, "pane": self.pane_json(id) }),
                Err(e) => err(e),
            },
            Request::Read { from, pane, lines } => {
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
            } => {
                if let Err(e) = self.may_control(from, pane) {
                    return err(e);
                }
                let p = self.panes.get_mut(&pane).unwrap();
                if p.exited.is_some() {
                    return err(format!("pane {pane} has exited"));
                }
                if p.parser.screen().bracketed_paste() && text.contains('\n') {
                    p.write(b"\x1b[200~");
                    p.write(text.as_bytes());
                    p.write(b"\x1b[201~");
                } else {
                    p.write(text.replace('\n', "\r").as_bytes());
                }
                if enter {
                    p.write(b"\r");
                    // Counts as busy right away, so a wait right after this
                    // doesn't see the previous turn's "done".
                    p.state = AgentState::Working;
                    p.working = true;
                    p.ring = None;
                    p.idle_armed = true;
                }
                json!({ "ok": true })
            }
            Request::Close { from, pane } => {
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

    /// Every pane, in workspace order.
    fn all_panes(&self) -> Vec<PaneId> {
        (0..self.workspaces.len())
            .flat_map(|i| self.ws_panes(i))
            .collect()
    }

    fn ws_of(&self, id: PaneId) -> Option<usize> {
        self.workspaces.iter().position(|w| w.root.contains(id))
    }

    pub fn pane_json(&self, id: PaneId) -> Value {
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

    pub fn spawn_agent(&mut self, req: SpawnReq) -> Result<PaneId, String> {
        let a = self.cfg.agents.clone();
        if !a.enabled {
            return Err("agent tools are off (agents.enabled)".into());
        }
        let from = req.from.filter(|f| self.panes.contains_key(f));
        let live = self
            .panes
            .values()
            .filter(|p| p.parent.is_some() && p.exited.is_none())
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
            .or_else(|| std::env::current_dir().ok());

        let base_ws = from.and_then(|f| self.ws_of(f)).unwrap_or(self.active);
        let own_tab = req.placement.as_deref() == Some("workspace") || self.workspaces.is_empty();
        let target = if own_tab {
            None
        } else {
            self.pick_slot(base_ws)
        };

        let r = inner(self.main_area);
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

        match target {
            Some((wi, leaf, split)) => {
                self.workspaces[wi].root.split(leaf, id, split);
                if self.workspaces[wi].zoom.is_some() {
                    self.workspaces[wi].zoom = None;
                }
            }
            None => {
                let name = if own_tab {
                    req.name.clone()
                } else {
                    Some(self.overflow_name(base_ws))
                };
                self.workspaces.push(Workspace {
                    name,
                    root: Node::Leaf(id),
                    focus: id,
                    zoom: None,
                });
            }
        }
        if req.focus {
            self.focus_pane(id);
        }
        let who = from.map(|f| format!(" by pane {f}")).unwrap_or_default();
        self.flash(
            format!("agent '{}' spawned{who}", self.panes[&id].title()),
            false,
        );
        Ok(id)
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
            self.workspaces[wi].root.rects(self.main_area, &mut rects);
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

    /// How many live agents a pane spawned (direct children), for its title.
    pub fn child_count(&self, id: PaneId) -> usize {
        self.panes
            .values()
            .filter(|p| p.parent == Some(id) && p.exited.is_none())
            .count()
    }

    /// Spawned agents in a workspace, listed under it in the sidebar.
    pub fn ws_agents(&self, i: usize) -> Vec<PaneId> {
        let mut v: Vec<PaneId> = self
            .ws_panes(i)
            .into_iter()
            .filter(|id| self.panes.get(id).is_some_and(|p| p.parent.is_some()))
            .collect();
        v.sort_unstable();
        v
    }

    /// Sidebar rows for workspace i: its block plus one row per agent (capped).
    pub fn ws_block_height(&self, i: usize) -> u16 {
        self.sidebar_block_height() + self.ws_agents(i).len().min(MAX_AGENT_ROWS) as u16
    }
}
