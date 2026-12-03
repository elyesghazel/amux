use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use ratatui::layout::Rect;

use crate::config::Config;
use crate::event::AppEvent;
use crate::ipc::{ClaudeFiles, NotifyMsg};
use crate::layout::{Node, PaneId};

use super::pane::{AgentState, Pane, RingKind, SpawnSpec, shorten_path};

const DEFAULT_NOMINAL: Rect = Rect::new(0, 0, 160, 48);

pub struct Workspace {
    pub name: Option<String>,
    pub root: Node,
    pub focus: PaneId,
    pub zoom: Option<PaneId>,
    /// Last outer area reported by the client, used for agent placement.
    pub nominal: Rect,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WsState {
    Idle,
    Working,
    Done,
    Attention,
    Error,
}

pub struct RingEvent {
    pub pane: PaneId,
    pub title: String,
    pub message: String,
}

/// Changes from server operations that require a client-side update.
pub enum ServerEffect {
    Ring(RingEvent),
    Closed {
        removed_workspace: Option<usize>,
    },
    AgentSpawned {
        pane: PaneId,
        activate: Option<usize>,
    },
}

pub struct Server {
    pub cfg: Config,
    pub panes: HashMap<PaneId, Pane>,
    pub workspaces: Vec<Workspace>,
    pub claude: Option<ClaudeFiles>,
    next_pane: PaneId,
    tx: Sender<AppEvent>,
    socket: PathBuf,
    last_info: Instant,
}

impl Server {
    pub fn new(
        cfg: Config,
        tx: Sender<AppEvent>,
        socket: PathBuf,
        claude: Option<ClaudeFiles>,
    ) -> Self {
        Self {
            cfg,
            panes: HashMap::new(),
            workspaces: Vec::new(),
            claude,
            next_pane: 1,
            tx,
            socket,
            last_info: Instant::now() - Duration::from_secs(10),
        }
    }

    pub(super) fn nominal(&self, workspace: usize) -> Rect {
        self.workspaces
            .get(workspace)
            .map_or(DEFAULT_NOMINAL, |w| w.nominal)
    }

    pub fn add_workspace(&mut self, id: PaneId, name: Option<String>, nominal: Rect) -> usize {
        self.workspaces.push(Workspace {
            name,
            root: Node::Leaf(id),
            focus: id,
            zoom: None,
            nominal,
        });
        self.workspaces.len() - 1
    }

    pub fn focus_pane(&mut self, id: PaneId) -> Option<usize> {
        let wi = self.ws_of(id)?;
        let ws = &mut self.workspaces[wi];
        ws.focus = id;
        ws.zoom = ws.zoom.filter(|z| *z == id);
        Some(wi)
    }

    pub fn focused_cwd(&self, focused: Option<PaneId>) -> Option<PathBuf> {
        let here = || std::env::current_dir().ok();
        if !self.cfg.inherit_cwd {
            return here();
        }
        focused
            .and_then(|p| self.panes.get(&p))
            .and_then(|p| p.cwd.clone())
            .or_else(here)
    }

    pub fn spawn(
        &mut self,
        preset_name: &str,
        cwd: Option<PathBuf>,
        rows: u16,
        cols: u16,
    ) -> Result<PaneId, String> {
        self.spawn_with(preset_name, cwd, rows, cols, None, None, None)
    }

    /// Start a pane from a preset. `task` is handed to the agent as its first
    /// prompt, `command` replaces the preset's command (run through $SHELL).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn spawn_with(
        &mut self,
        preset_name: &str,
        cwd: Option<PathBuf>,
        rows: u16,
        cols: u16,
        task: Option<&str>,
        command: Option<&str>,
        parent: Option<PaneId>,
    ) -> Result<PaneId, String> {
        let preset = self
            .cfg
            .preset(preset_name)
            .cloned()
            .ok_or_else(|| format!("no preset named '{preset_name}'"))?;
        let mut argv = match command {
            Some(c) => {
                let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
                vec![shell, "-c".into(), c.to_string()]
            }
            None => preset.command.clone(),
        };
        if let Some(t) = task.filter(|t| !t.trim().is_empty()) {
            if argv.is_empty() {
                return Err(format!(
                    "preset '{preset_name}' is a plain shell, it can't take a task (use command)"
                ));
            }
            argv.push(t.to_string());
        }
        let is_claude = command.is_none()
            && argv.first().is_some_and(|p| {
                std::path::Path::new(p)
                    .file_name()
                    .is_some_and(|n| n == "claude")
            });
        if is_claude
            && preset.claude_hooks
            && let Some(files) = &self.claude
        {
            argv.push("--settings".into());
            argv.push(files.settings.display().to_string());
            if let Some(m) = &files.mcp {
                argv.push("--mcp-config".into());
                argv.push(m.display().to_string());
            }
        }
        let mut env: Vec<(String, String)> = preset
            .env
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        env.push(("AMUX_SOCKET".into(), self.socket.display().to_string()));
        env.push(("AMUX".into(), "1".into()));
        if let Some(pp) = parent {
            env.push(("AMUX_PARENT".into(), pp.to_string()));
        }
        let id = self.next_pane;
        let label = if command.is_some() {
            "command"
        } else {
            preset.name.as_str()
        };
        let mut p = Pane::spawn(
            id,
            label,
            SpawnSpec {
                command: &argv,
                cwd: cwd.as_deref(),
                env,
            },
            rows,
            cols,
            self.cfg.scrollback,
            self.tx.clone(),
        )
        .map_err(|e| format!("{preset_name}: {e:#}"))?;
        p.parent = parent;
        self.next_pane += 1;
        self.panes.insert(id, p);
        Ok(id)
    }

    pub fn close_pane(&mut self, id: PaneId) -> Option<ServerEffect> {
        if let Some(mut p) = self.panes.remove(&id) {
            p.kill();
        }
        let wi = self.ws_of(id)?;
        let ws = self.workspaces.remove(wi);
        let Workspace {
            name,
            root,
            focus,
            zoom,
            nominal,
        } = ws;
        let removed_workspace = match root.remove(id) {
            Some(root) => {
                let mut ids = vec![];
                root.panes(&mut ids);
                let focus = if focus == id { ids[0] } else { focus };
                let zoom = zoom.filter(|z| *z != id);
                self.workspaces.insert(
                    wi,
                    Workspace {
                        name,
                        root,
                        focus,
                        zoom,
                        nominal,
                    },
                );
                None
            }
            None => Some(wi),
        };
        Some(ServerEffect::Closed { removed_workspace })
    }

    pub(super) fn ws_of(&self, id: PaneId) -> Option<usize> {
        self.workspaces.iter().position(|w| w.root.contains(id))
    }

    pub fn ws_name(&self, i: usize) -> String {
        let ws = &self.workspaces[i];
        if let Some(n) = &ws.name {
            return n.clone();
        }
        let Some(p) = self.panes.get(&ws.focus) else {
            return format!("workspace {}", i + 1);
        };
        match &p.cwd {
            Some(c) if shorten_path(c) == "~" => "~".into(),
            Some(c) => c
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| shorten_path(c)),
            None => p.title(),
        }
    }

    pub fn ws_panes(&self, i: usize) -> Vec<PaneId> {
        let mut v = vec![];
        self.workspaces[i].root.panes(&mut v);
        v
    }

    pub fn ws_state(&self, i: usize) -> WsState {
        let mut st = WsState::Idle;
        for id in self.ws_panes(i) {
            let Some(p) = self.panes.get(&id) else {
                continue;
            };
            let s = match (&p.ring, p.exited) {
                (Some(r), _) if r.kind == RingKind::Attention => WsState::Attention,
                (Some(_), _) => WsState::Done,
                (None, Some(c)) if c != 0 => WsState::Error,
                _ if p.working => WsState::Working,
                _ => WsState::Idle,
            };
            let rank = |s: WsState| match s {
                WsState::Idle => 0,
                WsState::Working => 1,
                WsState::Error => 2,
                WsState::Done => 3,
                WsState::Attention => 4,
            };
            if rank(s) > rank(st) {
                st = s;
            }
        }
        st
    }

    /// Latest ring message in a workspace.
    pub fn ws_message(&self, i: usize) -> Option<(String, bool)> {
        self.ws_panes(i)
            .iter()
            .filter_map(|id| self.panes.get(id))
            .filter_map(|p| p.ring.as_ref().map(|r| (r.at, r.message.clone(), true)))
            .max_by_key(|(at, _, _)| *at)
            .map(|(_, m, live)| (m, live))
            .or_else(|| {
                self.panes
                    .get(&self.workspaces[i].focus)
                    .and_then(|p| p.last_message.clone().map(|m| (m, false)))
            })
    }

    /// Every ringing pane, newest first.
    pub fn rings(&self) -> Vec<(usize, PaneId)> {
        // Agents that need you come before finished ones, newest first in each group.
        let mut v: Vec<(bool, Instant, usize, PaneId)> = vec![];
        for (wi, _) in self.workspaces.iter().enumerate() {
            for id in self.ws_panes(wi) {
                if let Some(r) = self.panes.get(&id).and_then(|p| p.ring.as_ref()) {
                    v.push((r.kind == RingKind::Attention, r.at, wi, id));
                }
            }
        }
        v.sort_by_key(|a| std::cmp::Reverse((a.0, a.1)));
        v.into_iter().map(|(_, _, w, p)| (w, p)).collect()
    }

    pub fn output(&mut self, id: PaneId, bytes: &[u8]) -> Option<RingEvent> {
        let rings = self.cfg.rings.clone();
        let p = self.panes.get_mut(&id)?;
        let (bell, notes) = p.process(bytes);
        if !p.hooked && p.idle_armed && rings.agents.contains(&p.fg) {
            p.working = true;
        }
        let mut ring = None;
        if rings.on_osc
            && let Some((title, body)) = notes.into_iter().last()
        {
            let msg = if body.is_empty() { title } else { body };
            ring = Some(if msg.is_empty() {
                "notification".to_string()
            } else {
                msg
            });
        }
        if ring.is_none() && bell && rings.on_bell {
            ring = Some("bell".into());
        }
        // Hooked agents report through hooks; ignore their duplicate OSCs.
        if let Some(msg) = ring
            && !p.hooked
        {
            p.set_ring(RingKind::Attention, msg);
            return self.fire(id);
        }
        None
    }

    pub fn exited(&mut self, id: PaneId) -> Option<ServerEffect> {
        let p = self.panes.get_mut(&id)?;
        let code = p.reap();
        if code == 0 && self.cfg.close_on_clean_exit {
            self.close_pane(id)
        } else {
            p.set_ring(RingKind::Attention, format!("exited with {code}"));
            p.state = AgentState::Exited;
            self.fire(id).map(ServerEffect::Ring)
        }
    }

    pub(super) fn notify(&mut self, msg: NotifyMsg, active: usize) -> Option<RingEvent> {
        let id = msg
            .pane
            .filter(|p| self.panes.contains_key(p))
            .or_else(|| self.workspaces.get(active).map(|w| w.focus))?;
        let p = self.panes.get_mut(&id)?;
        if msg.hook {
            p.hooked = true;
        }
        if msg.reply.is_some() {
            p.reply = msg.reply.clone();
        }
        let text = msg.message.clone().unwrap_or_default();
        match msg.kind.as_str() {
            "attention" => {
                p.set_ring(
                    RingKind::Attention,
                    if text.is_empty() {
                        "needs you".into()
                    } else {
                        text
                    },
                );
                return self.fire(id);
            }
            "done" => {
                let text = if text.is_empty() {
                    "done".to_string()
                } else {
                    text
                };
                if p.parent.is_some() {
                    // A spawned agent finishing is its parent's business: no ring,
                    // just the check mark in the sidebar. The parent rings when
                    // it is done with the results.
                    p.last_message = Some(text);
                    p.state = AgentState::Done;
                    p.working = false;
                    p.idle_armed = false;
                } else {
                    p.set_ring(RingKind::Done, text);
                    return self.fire(id);
                }
            }
            "working" => {
                p.working = true;
                p.ring = None;
                p.state = AgentState::Working;
            }
            _ => {
                p.working = false;
                p.ring = None;
            }
        }
        None
    }

    /// Report a ring and run the configured notification command.
    fn fire(&self, id: PaneId) -> Option<RingEvent> {
        let wi = self.ws_of(id)?;
        let p = self.panes.get(&id)?;
        let workspace = self.ws_name(wi);
        let title = format!("amux · {workspace}");
        let message = p.ring.as_ref()?.message.clone();
        let cmd = self.cfg.notify.command.trim();
        if !cmd.is_empty() {
            let _ = std::process::Command::new("sh")
                .arg("-c")
                .arg(cmd)
                .env("AMUX_TITLE", &title)
                .env("AMUX_MESSAGE", &message)
                .env("AMUX_PANE", id.to_string())
                .env("AMUX_WORKSPACE", workspace)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
        }
        Some(RingEvent {
            pane: id,
            title,
            message,
        })
    }

    /// Refresh process info and detect agents that have gone idle.
    pub fn tick(&mut self) -> (bool, Vec<RingEvent>) {
        let mut changed = false;
        if self.last_info.elapsed() >= Duration::from_secs(1) {
            self.last_info = Instant::now();
            for p in self.panes.values_mut() {
                p.refresh_info();
            }
            changed = true;
        }
        let idle = Duration::from_secs(self.cfg.rings.idle_secs.max(1));
        let mut went_idle = vec![];
        for (id, p) in self.panes.iter_mut() {
            if p.working && p.last_output.is_some_and(|t| t.elapsed() >= idle) {
                // Agents animate while busy, so silence means it stopped. Hooked
                // panes get their ring from the hook; this only ends the spinner
                // (e.g. a turn that died on an API error never sends Stop).
                p.working = false;
                if self.cfg.rings.on_idle && !p.hooked {
                    went_idle.push(*id);
                }
                changed = true;
            }
        }
        let mut rings = vec![];
        for id in went_idle {
            if let Some(p) = self.panes.get_mut(&id) {
                p.set_ring(RingKind::Done, "waiting for you".into());
            }
            rings.extend(self.fire(id));
        }
        (changed, rings)
    }
}
