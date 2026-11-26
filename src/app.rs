//! App state and everything that changes it: keys, mouse, PTY output, rings.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;

use crate::config::{Config, Palette};
use crate::event::AppEvent;
use crate::ipc::{ClaudeFiles, NotifyMsg};
use crate::keys::{self, KeySpec};
use crate::layout::{self, Dir, Node, PaneId, Split};
use crate::pane::{AgentState, Pane, RingKind, SpawnSpec, shorten_path};
use crate::settings;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    NewWorkspace,
    Launcher,
    SplitRight,
    SplitDown,
    ClosePane,
    Focus(Dir),
    Resize(Dir),
    Zoom,
    NextWorkspace,
    PrevWorkspace,
    Workspace(usize),
    NextAttention,
    Inbox,
    RenameWorkspace,
    Settings,
    ScrollMode,
    ToggleSidebar,
    Help,
    Quit,
}

impl Action {
    pub fn parse(name: &str) -> Option<Action> {
        use Action::*;
        Some(match name {
            "new_workspace" => NewWorkspace,
            "launcher" => Launcher,
            "split_right" => SplitRight,
            "split_down" => SplitDown,
            "close_pane" => ClosePane,
            "focus_left" => Focus(Dir::Left),
            "focus_right" => Focus(Dir::Right),
            "focus_up" => Focus(Dir::Up),
            "focus_down" => Focus(Dir::Down),
            "resize_left" => Resize(Dir::Left),
            "resize_right" => Resize(Dir::Right),
            "resize_up" => Resize(Dir::Up),
            "resize_down" => Resize(Dir::Down),
            "zoom" => Zoom,
            "next_workspace" => NextWorkspace,
            "prev_workspace" => PrevWorkspace,
            "next_attention" => NextAttention,
            "inbox" => Inbox,
            "rename_workspace" => RenameWorkspace,
            "settings" => Settings,
            "scroll_mode" => ScrollMode,
            "toggle_sidebar" => ToggleSidebar,
            "help" => Help,
            "quit" => Quit,
            n => Workspace(
                n.strip_prefix("workspace_")?
                    .parse::<usize>()
                    .ok()?
                    .checked_sub(1)?,
            ),
        })
    }

    /// Caption text for show_keys.
    pub fn label(self) -> String {
        use Action::*;
        match self {
            NewWorkspace => "new workspace".into(),
            Launcher => "launch an agent".into(),
            SplitRight => "split right".into(),
            SplitDown => "split down".into(),
            ClosePane => "close pane".into(),
            Focus(_) => "move focus".into(),
            Resize(_) => "resize pane".into(),
            Zoom => "zoom pane".into(),
            NextWorkspace => "next workspace".into(),
            PrevWorkspace => "previous workspace".into(),
            Workspace(i) => format!("workspace {}", i + 1),
            NextAttention => "jump to the agent that needs you".into(),
            Inbox => "ring inbox".into(),
            RenameWorkspace => "rename workspace".into(),
            Settings => "settings".into(),
            ScrollMode => "scroll back".into(),
            ToggleSidebar => "toggle sidebar".into(),
            Help => "help".into(),
            Quit => "quit".into(),
        }
    }

    pub fn describe(name: &str) -> &'static str {
        match name {
            "new_workspace" => "new workspace (default preset)",
            "launcher" => "launch a preset (agent picker)",
            "split_right" => "split right",
            "split_down" => "split down",
            "close_pane" => "close pane",
            "focus_left" | "focus_right" | "focus_up" | "focus_down" => "move focus",
            "resize_left" | "resize_right" | "resize_up" | "resize_down" => "resize pane",
            "zoom" => "zoom pane",
            "next_workspace" => "next workspace",
            "prev_workspace" => "previous workspace",
            "next_attention" => "jump to latest ring",
            "inbox" => "notification inbox",
            "rename_workspace" => "rename workspace",
            "settings" => "settings",
            "scroll_mode" => "scroll back",
            "toggle_sidebar" => "toggle sidebar",
            "help" => "this help",
            "quit" => "quit",
            _ => "switch to workspace",
        }
    }
}

pub struct Workspace {
    pub name: Option<String>,
    pub root: Node,
    pub focus: PaneId,
    pub zoom: Option<PaneId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchTarget {
    NewWorkspace,
    SplitRight,
    SplitDown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confirm {
    ClosePane(PaneId),
    Quit,
}

pub enum Overlay {
    None,
    Help {
        scroll: u16,
    },
    Settings {
        sel: usize,
        edit: Option<String>,
        dirty: bool,
    },
    Launcher {
        sel: usize,
    },
    Rename {
        buf: String,
    },
    Inbox {
        sel: usize,
    },
    Confirm(Confirm),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WsState {
    Idle,
    Working,
    Done,
    Attention,
    Error,
}

pub struct App {
    pub cfg: Config,
    pub pal: Palette,
    pub panes: HashMap<PaneId, Pane>,
    pub workspaces: Vec<Workspace>,
    pub active: usize,
    next_pane: PaneId,
    tx: Sender<AppEvent>,
    socket: PathBuf,
    pub claude: Option<ClaudeFiles>,
    pub prefix: KeySpec,
    pub prefix_armed: bool,
    prefix_binds: Vec<(KeySpec, Action)>,
    direct_binds: Vec<(KeySpec, Action)>,
    pub overlay: Overlay,
    pub scroll_mode: bool,
    pub flash: Option<(String, Instant, bool)>,
    /// Last hotkey and what it did, shown when show_keys is on.
    /// Chords (each a list of keycaps), what they did, when.
    pub caption: Option<(Vec<Vec<String>>, String, Instant)>,
    pub quit: bool,
    pub outer_focused: bool,
    pub area: Rect,
    pub main_area: Rect,
    pub sidebar_area: Option<Rect>,
    pub status_area: Rect,
    /// Outer rects of the active workspace's panes.
    pub pane_rects: Vec<(PaneId, Rect)>,
    pub sidebar_hits: Vec<(Rect, usize)>,
    /// Bytes for the outer terminal (notifications, mode switches).
    pub out: Vec<u8>,
    pub started: Instant,
    last_info: Instant,
}

pub fn inner(r: Rect) -> Rect {
    Rect {
        x: r.x + 1,
        y: r.y + 1,
        width: r.width.saturating_sub(2),
        height: r.height.saturating_sub(2),
    }
}

impl App {
    pub fn new(
        cfg: Config,
        tx: Sender<AppEvent>,
        socket: PathBuf,
        claude: Option<ClaudeFiles>,
    ) -> App {
        let mut app = App {
            pal: Palette::from(&cfg.theme),
            cfg,
            panes: HashMap::new(),
            workspaces: Vec::new(),
            active: 0,
            next_pane: 1,
            tx,
            socket,
            claude,
            prefix: keys::parse_spec("ctrl+b").unwrap(),
            prefix_armed: false,
            prefix_binds: vec![],
            direct_binds: vec![],
            overlay: Overlay::None,
            scroll_mode: false,
            flash: None,
            caption: None,
            quit: false,
            outer_focused: true,
            area: Rect::default(),
            main_area: Rect::default(),
            sidebar_area: None,
            status_area: Rect::default(),
            pane_rects: vec![],
            sidebar_hits: vec![],
            out: vec![],
            started: Instant::now(),
            last_info: Instant::now() - Duration::from_secs(10),
        };
        app.rebuild_keys();
        app
    }

    pub fn rebuild_keys(&mut self) {
        self.prefix = keys::parse_spec(&self.cfg.prefix).unwrap_or_else(|| {
            self.flash(
                format!("bad prefix '{}', using ctrl+b", self.cfg.prefix),
                true,
            );
            keys::parse_spec("ctrl+b").unwrap()
        });
        let build = |table: &std::collections::BTreeMap<String, Vec<String>>,
                     bad: &mut Vec<String>| {
            let mut out = vec![];
            for (name, specs) in table {
                let Some(action) = Action::parse(name) else {
                    bad.push(name.clone());
                    continue;
                };
                for s in specs {
                    match keys::parse_spec(s) {
                        Some(k) => out.push((k, action)),
                        None => bad.push(s.clone()),
                    }
                }
            }
            out
        };
        let mut bad = vec![];
        self.prefix_binds = build(&self.cfg.keys.prefix, &mut bad);
        self.direct_binds = build(&self.cfg.keys.direct, &mut bad);
        if !bad.is_empty() {
            self.flash(
                format!("unknown keys/actions in config: {}", bad.join(", ")),
                true,
            );
        }
    }

    pub fn flash(&mut self, msg: impl Into<String>, error: bool) {
        self.flash = Some((msg.into(), Instant::now(), error));
    }

    // ----- panes & workspaces -------------------------------------------

    pub fn ws(&self) -> Option<&Workspace> {
        self.workspaces.get(self.active)
    }

    pub fn focused(&self) -> Option<PaneId> {
        self.ws().map(|w| w.focus)
    }

    fn focused_cwd(&self) -> Option<PathBuf> {
        let here = || std::env::current_dir().ok();
        if !self.cfg.inherit_cwd {
            return here();
        }
        self.focused()
            .and_then(|p| self.panes.get(&p))
            .and_then(|p| p.cwd.clone())
            .or_else(here)
    }

    fn spawn(
        &mut self,
        preset_name: &str,
        cwd: Option<PathBuf>,
        rows: u16,
        cols: u16,
    ) -> Option<PaneId> {
        match self.spawn_with(preset_name, cwd, rows, cols, None, None, None) {
            Ok(id) => Some(id),
            Err(e) => {
                self.flash(e, true);
                None
            }
        }
    }

    /// Start a pane from a preset. `task` is handed to the agent as its first
    /// prompt, `command` replaces the preset's command (run through $SHELL).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn_with(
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

    pub fn new_workspace(&mut self, preset: &str) -> bool {
        let cwd = self.focused_cwd();
        let r = inner(self.main_area);
        let Some(id) = self.spawn(preset, cwd, r.height.max(10), r.width.max(20)) else {
            return false;
        };
        self.workspaces.push(Workspace {
            name: None,
            root: Node::Leaf(id),
            focus: id,
            zoom: None,
        });
        self.set_active(self.workspaces.len() - 1);
        true
    }

    fn split(&mut self, preset: &str, split: Split) {
        let Some(focus) = self.focused() else { return };
        let cwd = self.focused_cwd();
        let rect = self
            .pane_rects
            .iter()
            .find(|(p, _)| *p == focus)
            .map(|(_, r)| inner(*r))
            .unwrap_or(self.main_area);
        let (rows, cols) = match split {
            Split::Horizontal => (rect.height, rect.width / 2),
            Split::Vertical => (rect.height / 2, rect.width),
        };
        let Some(id) = self.spawn(preset, cwd, rows, cols) else {
            return;
        };
        let ws = &mut self.workspaces[self.active];
        ws.root.split(focus, id, split);
        ws.focus = id;
        ws.zoom = None;
    }

    pub fn close_pane(&mut self, id: PaneId) {
        if let Some(mut p) = self.panes.remove(&id) {
            p.kill();
        }
        let Some(wi) = self.workspaces.iter().position(|w| w.root.contains(id)) else {
            return;
        };
        let ws = self.workspaces.remove(wi);
        let Workspace {
            name,
            root,
            focus,
            zoom,
        } = ws;
        match root.remove(id) {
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
                    },
                );
            }
            None => {
                if self.active > wi || self.active >= self.workspaces.len() {
                    self.active = self.active.saturating_sub(1);
                }
            }
        }
        if self.workspaces.is_empty() {
            self.quit = true;
        } else {
            self.on_focus();
        }
    }

    fn set_active(&mut self, i: usize) {
        if i < self.workspaces.len() {
            self.active = i;
            self.scroll_mode = false;
            self.on_focus();
        }
    }

    pub(crate) fn focus_pane(&mut self, id: PaneId) {
        if let Some(wi) = self.workspaces.iter().position(|w| w.root.contains(id)) {
            self.workspaces[wi].focus = id;
            if self.workspaces[wi].zoom.is_some_and(|z| z != id) {
                self.workspaces[wi].zoom = None;
            }
            self.set_active(wi);
        }
    }

    /// Focus moved: maybe clear the ring of the pane you now look at.
    fn on_focus(&mut self) {
        if !self.cfg.rings.clear_on_focus {
            return;
        }
        if let Some(p) = self.focused().and_then(|id| self.panes.get_mut(&id)) {
            p.ring = None;
        }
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
        v.sort_by(|a, b| (b.0, b.1).cmp(&(a.0, a.1)));
        v.into_iter().map(|(_, _, w, p)| (w, p)).collect()
    }

    // ----- layout ----------------------------------------------------------

    pub fn layout(&mut self, area: Rect) {
        self.area = area;
        let status_h = if area.height > 3 { 1 } else { 0 };
        self.status_area = Rect {
            y: area.y + area.height - status_h,
            height: status_h,
            ..area
        };
        let body = Rect {
            height: area.height - status_h,
            ..area
        };
        let sw = self.cfg.sidebar.width.min(body.width / 2);
        let show_sidebar = self.cfg.sidebar.visible && body.width >= sw + 20;
        if show_sidebar {
            let left = self.cfg.sidebar.position != "right";
            let sb = Rect {
                x: if left {
                    body.x
                } else {
                    body.x + body.width - sw
                },
                width: sw,
                ..body
            };
            self.main_area = Rect {
                x: if left { body.x + sw } else { body.x },
                width: body.width - sw,
                ..body
            };
            self.sidebar_area = Some(sb);
            // Hit boxes for clicking workspaces (must match ui::draw_sidebar).
            self.sidebar_hits.clear();
            let mut y = sb.y + 2;
            for i in 0..self.workspaces.len() {
                let per = self.ws_block_height(i);
                if y + 1 > sb.y + sb.height {
                    break;
                }
                self.sidebar_hits.push((
                    Rect {
                        x: sb.x,
                        y,
                        width: sb.width,
                        height: per.min(sb.y + sb.height - y),
                    },
                    i,
                ));
                y += per + 1;
            }
        } else {
            self.main_area = body;
            self.sidebar_area = None;
            self.sidebar_hits.clear();
        }

        // Size every pane of every workspace, so background agents render right.
        let main = self.main_area;
        let mut active_rects = vec![];
        for (wi, ws) in self.workspaces.iter().enumerate() {
            let mut rects = vec![];
            match ws.zoom {
                Some(z) if ws.root.contains(z) => rects.push((z, main)),
                _ => ws.root.rects(main, &mut rects),
            }
            for (id, r) in &rects {
                if let Some(p) = self.panes.get_mut(id) {
                    let ir = inner(*r);
                    p.resize(ir.height, ir.width);
                }
            }
            if wi == self.active {
                active_rects = rects;
            }
        }
        self.pane_rects = active_rects;
        for p in self.panes.values_mut() {
            p.parser.screen_mut().set_scrollback(p.scroll);
            p.scroll = p.parser.screen().scrollback();
        }
    }

    pub fn sidebar_block_height(&self) -> u16 {
        let sb = &self.cfg.sidebar;
        1 + u16::from(sb.show_cwd || sb.show_branch) + u16::from(sb.show_message)
    }

    // ----- events ----------------------------------------------------------

    pub fn handle(&mut self, ev: AppEvent) {
        match ev {
            AppEvent::Input(e) => self.input(e),
            AppEvent::Output(id, bytes) => self.output(id, &bytes),
            AppEvent::Exited(id) => self.exited(id),
            AppEvent::Request(req, reply) => {
                let v = self.request(req);
                let _ = reply.send(v);
            }
        }
    }

    fn output(&mut self, id: PaneId, bytes: &[u8]) {
        let rings = self.cfg.rings.clone();
        let Some(p) = self.panes.get_mut(&id) else {
            return;
        };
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
        if let Some(msg) = ring {
            // Hooked agents report through hooks; ignore their duplicate OSCs.
            if !p.hooked {
                p.set_ring(RingKind::Attention, msg);
                self.fire(id);
            }
        }
    }

    fn exited(&mut self, id: PaneId) {
        let Some(p) = self.panes.get_mut(&id) else {
            return;
        };
        let code = p.reap();
        if code == 0 && self.cfg.close_on_clean_exit {
            self.close_pane(id);
        } else {
            p.set_ring(RingKind::Attention, format!("exited with {code}"));
            p.state = AgentState::Exited;
            self.fire(id);
        }
    }

    pub(crate) fn notify(&mut self, msg: NotifyMsg) {
        let id = msg
            .pane
            .filter(|p| self.panes.contains_key(p))
            .or_else(|| self.focused());
        let Some(id) = id else { return };
        let Some(p) = self.panes.get_mut(&id) else {
            return;
        };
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
                self.fire(id);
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
                    self.fire(id);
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
    }

    /// A ring went up: tell the outer terminal and/or run the hook command.
    fn fire(&mut self, id: PaneId) {
        let Some(wi) = self.workspaces.iter().position(|w| w.root.contains(id)) else {
            return;
        };
        let Some(p) = self.panes.get(&id) else { return };
        let looking = self.outer_focused && wi == self.active && self.workspaces[wi].focus == id;
        let title = format!("amux · {}", self.ws_name(wi));
        let message = p
            .ring
            .as_ref()
            .map(|r| r.message.clone())
            .unwrap_or_default();
        let clean = |s: &str| {
            s.chars()
                .filter(|c| !c.is_control() && *c != ';')
                .collect::<String>()
        };
        if !(self.cfg.notify.only_unfocused && looking) {
            let (t, m) = (clean(&title), clean(&message));
            let seq = match self.cfg.notify.terminal.as_str() {
                "osc9" => format!("\x1b]9;{t}: {m}\x07"),
                "osc777" => format!("\x1b]777;notify;{t};{m}\x07"),
                "osc99" => format!("\x1b]99;;{t}: {m}\x1b\\"),
                "bell" => "\x07".to_string(),
                _ => String::new(),
            };
            if !seq.is_empty() {
                if std::env::var_os("TMUX").is_some() && seq != "\x07" {
                    // tmux passthrough so the notification reaches the real terminal.
                    self.out.extend_from_slice(
                        format!("\x1bPtmux;{}\x1b\\", seq.replace('\x1b', "\x1b\x1b")).as_bytes(),
                    );
                } else {
                    self.out.extend_from_slice(seq.as_bytes());
                }
            }
        }
        let cmd = self.cfg.notify.command.trim();
        if !cmd.is_empty() {
            let _ = std::process::Command::new("sh")
                .arg("-c")
                .arg(cmd)
                .env("AMUX_TITLE", &title)
                .env("AMUX_MESSAGE", &message)
                .env("AMUX_PANE", id.to_string())
                .env("AMUX_WORKSPACE", self.ws_name(wi))
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
        }
    }

    /// Periodic work: process info, idle detection. Returns true if something changed.
    pub fn tick(&mut self) -> bool {
        let mut changed = false;
        if self
            .caption
            .as_ref()
            .is_some_and(|c| !self.prefix_armed && c.2.elapsed() >= Duration::from_millis(2200))
        {
            self.caption = None;
            changed = true;
        }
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
        for id in went_idle {
            if let Some(p) = self.panes.get_mut(&id) {
                p.set_ring(RingKind::Done, "waiting for you".into());
            }
            self.fire(id);
        }
        if self
            .flash
            .as_ref()
            .is_some_and(|(_, t, _)| t.elapsed() > Duration::from_secs(4))
        {
            self.flash = None;
            changed = true;
        }
        changed
    }

    pub fn animating(&self) -> bool {
        self.caption.is_some()
            || self.panes.values().any(|p| {
                p.working
                    || (self.cfg.rings.pulse
                        && p.ring
                            .as_ref()
                            .is_some_and(|r| r.kind == RingKind::Attention))
            })
    }

    fn input(&mut self, ev: Event) {
        match ev {
            Event::Key(k) if k.kind != KeyEventKind::Release => self.key(k),
            Event::Mouse(m) => self.mouse(m),
            Event::Paste(text) => {
                if !matches!(self.overlay, Overlay::None) {
                    if let Overlay::Rename { buf }
                    | Overlay::Settings {
                        edit: Some(buf), ..
                    } = &mut self.overlay
                    {
                        buf.push_str(&text.replace(['\n', '\r'], " "));
                    }
                    return;
                }
                if let Some(p) = self.focused().and_then(|id| self.panes.get_mut(&id)) {
                    p.scroll = 0;
                    if p.parser.screen().bracketed_paste() {
                        p.write(b"\x1b[200~");
                        p.write(text.as_bytes());
                        p.write(b"\x1b[201~");
                    } else {
                        p.write(text.replace("\r\n", "\r").replace('\n', "\r").as_bytes());
                    }
                }
            }
            Event::FocusGained => {
                self.outer_focused = true;
                self.on_focus();
            }
            Event::FocusLost => self.outer_focused = false,
            _ => {}
        }
    }

    fn show_key(&mut self, keys: Vec<Vec<String>>, label: impl Into<String>) {
        if self.cfg.show_keys {
            self.caption = Some((keys, label.into(), Instant::now()));
        }
    }

    /// What a key does in the open overlay, for the caption. None: don't caption it.
    fn overlay_label(&self, k: &KeyEvent) -> Option<&'static str> {
        use KeyCode::*;
        Some(match (&self.overlay, k.code) {
            (Overlay::Launcher { .. }, Enter) => "start in a new workspace",
            (Overlay::Launcher { .. }, Char('|') | Char('v') | Right) => "start as a split right",
            (Overlay::Launcher { .. }, Char('-') | Char('s') | Char('d')) => {
                "start as a split down"
            }
            (Overlay::Inbox { .. }, Enter) => "jump to it",
            (Overlay::Inbox { .. }, Char('x')) => "dismiss",
            (Overlay::Inbox { .. }, Char('c')) => "clear all",
            (Overlay::Confirm(_), Char('y') | Enter) => "confirm",
            (Overlay::Rename { .. }, Enter) => "rename",
            (Overlay::Rename { .. }, _) => return None,
            (_, Up | Down | Char('j') | Char('k') | Tab | BackTab) => "",
            (_, Esc) => "close",
            _ => return None,
        })
    }

    fn key(&mut self, k: KeyEvent) {
        if !matches!(self.overlay, Overlay::None) {
            if let Some(l) = self.overlay_label(&k) {
                self.show_key(vec![keys::caps(&k)], l);
            }
            self.overlay_key(k);
            return;
        }
        if self.prefix_armed {
            self.prefix_armed = false;
            let pre = keys::spec_caps(&self.cfg.prefix);
            if keys::matches(&self.prefix, &k) {
                self.send_key(&k);
                return;
            }
            if k.code == KeyCode::Esc {
                self.caption = None;
                return;
            }
            if let Some(a) = self
                .prefix_binds
                .iter()
                .find(|(s, _)| keys::matches(s, &k))
                .map(|(_, a)| *a)
            {
                self.show_key(vec![pre, keys::caps(&k)], a.label());
                self.run(a);
            }
            return;
        }
        if self.scroll_mode && self.scroll_key(&k) {
            return;
        }
        if keys::matches(&self.prefix, &k) {
            self.prefix_armed = true;
            self.show_key(vec![keys::spec_caps(&self.cfg.prefix)], "");
            return;
        }
        if let Some(a) = self
            .direct_binds
            .iter()
            .find(|(s, _)| keys::matches(s, &k))
            .map(|(_, a)| *a)
        {
            self.show_key(vec![keys::caps(&k)], a.label());
            self.run(a);
            return;
        }
        self.send_key(&k);
    }

    fn send_key(&mut self, k: &KeyEvent) {
        let Some(p) = self.focused().and_then(|id| self.panes.get_mut(&id)) else {
            return;
        };
        let bytes = keys::encode_key(k, p.app_cursor());
        if bytes.is_empty() {
            return;
        }
        p.scroll = 0;
        p.ring = None;
        if k.code == KeyCode::Enter && p.exited.is_none() {
            p.idle_armed = true;
        }
        p.write(&bytes);
    }

    /// Keys while in scroll mode. Returns false to pass the key through.
    fn scroll_key(&mut self, k: &KeyEvent) -> bool {
        let Some(p) = self.focused().and_then(|id| self.panes.get_mut(&id)) else {
            return false;
        };
        let page = p.size.0 as usize;
        match k.code {
            KeyCode::Up | KeyCode::Char('k') => p.scroll += 1,
            KeyCode::Down | KeyCode::Char('j') => p.scroll = p.scroll.saturating_sub(1),
            KeyCode::PageUp | KeyCode::Char('b') => p.scroll += page,
            KeyCode::PageDown | KeyCode::Char('f') | KeyCode::Char(' ') => {
                p.scroll = p.scroll.saturating_sub(page)
            }
            KeyCode::Char('u') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                p.scroll += page / 2
            }
            KeyCode::Char('d') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                p.scroll = p.scroll.saturating_sub(page / 2)
            }
            KeyCode::Char('g') | KeyCode::Home => p.scroll = usize::MAX / 2,
            KeyCode::Char('G') | KeyCode::End => p.scroll = 0,
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => {
                p.scroll = 0;
                self.scroll_mode = false;
            }
            _ => {
                return if keys::matches(&self.prefix, k) {
                    false
                } else {
                    true
                };
            }
        }
        true
    }

    pub fn run(&mut self, a: Action) {
        match a {
            Action::NewWorkspace => {
                let p = self.cfg.default_preset.clone();
                self.new_workspace(&p);
            }
            Action::Launcher => self.overlay = Overlay::Launcher { sel: 0 },
            Action::SplitRight => {
                let p = self.cfg.default_preset.clone();
                self.split(&p, Split::Horizontal)
            }
            Action::SplitDown => {
                let p = self.cfg.default_preset.clone();
                self.split(&p, Split::Vertical)
            }
            Action::ClosePane => {
                if let Some(id) = self.focused() {
                    let running = self.panes.get(&id).is_some_and(|p| p.exited.is_none());
                    if self.cfg.confirm_close && running {
                        self.overlay = Overlay::Confirm(Confirm::ClosePane(id));
                    } else {
                        self.close_pane(id);
                    }
                }
            }
            Action::Focus(d) => {
                if let Some(cur) = self.focused() {
                    let mut rects = vec![];
                    self.workspaces[self.active]
                        .root
                        .rects(self.main_area, &mut rects);
                    if let Some(n) = layout::neighbor(&rects, cur, d) {
                        self.focus_pane(n);
                    }
                }
            }
            Action::Resize(d) => {
                if let Some(cur) = self.focused() {
                    self.workspaces[self.active].root.resize(cur, d, 0.05);
                }
            }
            Action::Zoom => {
                if let Some(ws) = self.workspaces.get_mut(self.active) {
                    ws.zoom = if ws.zoom.is_some() {
                        None
                    } else {
                        Some(ws.focus)
                    };
                }
            }
            Action::NextWorkspace => {
                let n = self.workspaces.len();
                if n > 0 {
                    self.set_active((self.active + 1) % n)
                }
            }
            Action::PrevWorkspace => {
                let n = self.workspaces.len();
                if n > 0 {
                    self.set_active((self.active + n - 1) % n)
                }
            }
            Action::Workspace(i) => self.set_active(i),
            Action::NextAttention => {
                let cur = self.focused();
                match self.rings().into_iter().find(|(_, p)| Some(*p) != cur) {
                    Some((_, p)) => self.focus_pane(p),
                    None => self.flash("no rings", false),
                }
            }
            Action::Inbox => self.overlay = Overlay::Inbox { sel: 0 },
            Action::RenameWorkspace => {
                let buf = self.ws().and_then(|w| w.name.clone()).unwrap_or_default();
                self.overlay = Overlay::Rename { buf };
            }
            Action::Settings => {
                self.overlay = Overlay::Settings {
                    sel: 0,
                    edit: None,
                    dirty: false,
                }
            }
            Action::ScrollMode => self.scroll_mode = !self.scroll_mode,
            Action::ToggleSidebar => self.cfg.sidebar.visible = !self.cfg.sidebar.visible,
            Action::Help => self.overlay = Overlay::Help { scroll: 0 },
            Action::Quit => {
                if self.cfg.confirm_close {
                    self.overlay = Overlay::Confirm(Confirm::Quit);
                } else {
                    self.quit = true;
                }
            }
        }
    }

    fn overlay_key(&mut self, k: KeyEvent) {
        let overlay = std::mem::replace(&mut self.overlay, Overlay::None);
        self.overlay = match overlay {
            Overlay::None => Overlay::None,
            Overlay::Help { scroll } => match k.code {
                KeyCode::Down | KeyCode::Char('j') => Overlay::Help { scroll: scroll + 1 },
                KeyCode::Up | KeyCode::Char('k') => Overlay::Help {
                    scroll: scroll.saturating_sub(1),
                },
                KeyCode::PageDown => Overlay::Help {
                    scroll: scroll + 10,
                },
                KeyCode::PageUp => Overlay::Help {
                    scroll: scroll.saturating_sub(10),
                },
                _ => Overlay::None,
            },
            Overlay::Confirm(c) => {
                if matches!(
                    k.code,
                    KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter
                ) {
                    match c {
                        Confirm::ClosePane(id) => self.close_pane(id),
                        Confirm::Quit => self.quit = true,
                    }
                }
                Overlay::None
            }
            Overlay::Rename { mut buf } => match k.code {
                KeyCode::Enter => {
                    let name = buf.trim().to_string();
                    if let Some(ws) = self.workspaces.get_mut(self.active) {
                        ws.name = (!name.is_empty()).then_some(name);
                    }
                    Overlay::None
                }
                KeyCode::Esc => Overlay::None,
                KeyCode::Backspace => {
                    buf.pop();
                    Overlay::Rename { buf }
                }
                KeyCode::Char(c) if !k.modifiers.contains(KeyModifiers::CONTROL) => {
                    buf.push(c);
                    Overlay::Rename { buf }
                }
                _ => Overlay::Rename { buf },
            },
            Overlay::Launcher { sel } => {
                let n = self.cfg.presets.len().max(1);
                let target = match k.code {
                    KeyCode::Enter => Some(LaunchTarget::NewWorkspace),
                    KeyCode::Char('|') | KeyCode::Char('v') | KeyCode::Right => {
                        Some(LaunchTarget::SplitRight)
                    }
                    KeyCode::Char('-') | KeyCode::Char('s') | KeyCode::Char('d') => {
                        Some(LaunchTarget::SplitDown)
                    }
                    _ => None,
                };
                if let Some(t) = target {
                    if let Some(name) = self.cfg.presets.get(sel).map(|p| p.name.clone()) {
                        if self.workspaces.is_empty() || t == LaunchTarget::NewWorkspace {
                            self.new_workspace(&name);
                        } else {
                            self.split(
                                &name,
                                if t == LaunchTarget::SplitRight {
                                    Split::Horizontal
                                } else {
                                    Split::Vertical
                                },
                            );
                        }
                    }
                    Overlay::None
                } else {
                    match k.code {
                        KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
                            Overlay::Launcher { sel: (sel + 1) % n }
                        }
                        KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => Overlay::Launcher {
                            sel: (sel + n - 1) % n,
                        },
                        KeyCode::Char(c) if c.is_ascii_digit() && c != '0' => {
                            let i = c as usize - '1' as usize;
                            Overlay::Launcher { sel: i.min(n - 1) }
                        }
                        _ => Overlay::None,
                    }
                }
            }
            Overlay::Inbox { sel } => {
                let rings = self.rings();
                let n = rings.len();
                match k.code {
                    KeyCode::Down | KeyCode::Char('j') if n > 0 => {
                        Overlay::Inbox { sel: (sel + 1) % n }
                    }
                    KeyCode::Up | KeyCode::Char('k') if n > 0 => Overlay::Inbox {
                        sel: (sel + n - 1) % n,
                    },
                    KeyCode::Enter => {
                        if let Some((_, p)) = rings.get(sel) {
                            self.focus_pane(*p);
                        }
                        Overlay::None
                    }
                    KeyCode::Char('c') => {
                        for p in self.panes.values_mut() {
                            p.ring = None;
                        }
                        Overlay::None
                    }
                    KeyCode::Char('x') | KeyCode::Delete => {
                        if let Some((_, p)) = rings.get(sel)
                            && let Some(p) = self.panes.get_mut(p)
                        {
                            p.ring = None;
                        }
                        Overlay::Inbox {
                            sel: sel.min(n.saturating_sub(2)),
                        }
                    }
                    KeyCode::Down | KeyCode::Up | KeyCode::Char('j') | KeyCode::Char('k') => {
                        Overlay::Inbox { sel }
                    }
                    _ => Overlay::None,
                }
            }
            Overlay::Settings { sel, edit, dirty } => self.settings_key(k, sel, edit, dirty),
        };
    }

    fn settings_key(
        &mut self,
        k: KeyEvent,
        sel: usize,
        edit: Option<String>,
        dirty: bool,
    ) -> Overlay {
        let items = settings::flat();
        let n = items.len();
        let item = items[sel.min(n - 1)].1;
        if let Some(mut buf) = edit {
            return match k.code {
                KeyCode::Enter => {
                    match settings::set(&mut self.cfg, item.key, &buf) {
                        Ok(()) => self.applied(),
                        Err(e) => self.flash(e, true),
                    }
                    Overlay::Settings {
                        sel,
                        edit: None,
                        dirty: true,
                    }
                }
                KeyCode::Esc => Overlay::Settings {
                    sel,
                    edit: None,
                    dirty,
                },
                KeyCode::Backspace => {
                    buf.pop();
                    Overlay::Settings {
                        sel,
                        edit: Some(buf),
                        dirty,
                    }
                }
                KeyCode::Char(c) if !k.modifiers.contains(KeyModifiers::CONTROL) => {
                    buf.push(c);
                    Overlay::Settings {
                        sel,
                        edit: Some(buf),
                        dirty,
                    }
                }
                _ => Overlay::Settings {
                    sel,
                    edit: Some(buf),
                    dirty,
                },
            };
        }
        match k.code {
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => Overlay::Settings {
                sel: (sel + 1) % n,
                edit: None,
                dirty,
            },
            KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => Overlay::Settings {
                sel: (sel + n - 1) % n,
                edit: None,
                dirty,
            },
            KeyCode::Left
            | KeyCode::Right
            | KeyCode::Char('h')
            | KeyCode::Char('l')
            | KeyCode::Char(' ')
            | KeyCode::Enter => {
                if matches!(item.kind, settings::Kind::Text) {
                    if matches!(k.code, KeyCode::Enter | KeyCode::Char(' ')) {
                        return Overlay::Settings {
                            sel,
                            edit: Some(settings::get(&self.cfg, item.key)),
                            dirty,
                        };
                    }
                    return Overlay::Settings {
                        sel,
                        edit: None,
                        dirty,
                    };
                }
                let dir = if matches!(k.code, KeyCode::Left | KeyCode::Char('h')) {
                    -1
                } else {
                    1
                };
                match settings::step(&mut self.cfg, item, dir) {
                    Ok(()) => self.applied(),
                    Err(e) => self.flash(e, true),
                }
                Overlay::Settings {
                    sel,
                    edit: None,
                    dirty: true,
                }
            }
            KeyCode::Char('s') | KeyCode::Char('w') => {
                match self.cfg.save() {
                    Ok(p) => self.flash(format!("saved {}", shorten_path(&p)), false),
                    Err(e) => self.flash(format!("save failed: {e:#}"), true),
                }
                Overlay::Settings {
                    sel,
                    edit: None,
                    dirty: false,
                }
            }
            KeyCode::Char('e') => {
                self.flash(
                    format!(
                        "config file: {}",
                        shorten_path(&crate::config::config_path())
                    ),
                    false,
                );
                Overlay::Settings {
                    sel,
                    edit: None,
                    dirty,
                }
            }
            _ => {
                if dirty {
                    self.flash(
                        "settings changed for this session, prefix s then s saves them",
                        false,
                    );
                }
                Overlay::None
            }
        }
    }

    /// A setting changed live.
    fn applied(&mut self) {
        let mouse_before = self.cfg.mouse;
        self.pal = Palette::from(&self.cfg.theme);
        self.rebuild_keys();
        let _ = mouse_before;
        let mut buf = vec![];
        if self.cfg.mouse {
            let _ = crossterm::execute!(buf, crossterm::event::EnableMouseCapture);
        } else {
            let _ = crossterm::execute!(buf, crossterm::event::DisableMouseCapture);
        }
        self.out.extend(buf);
    }

    fn mouse(&mut self, m: MouseEvent) {
        if !self.cfg.mouse || !matches!(self.overlay, Overlay::None) {
            return;
        }
        let (x, y) = (m.column, m.row);
        let contains = |r: &Rect| x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height;

        if let MouseEventKind::Down(MouseButton::Left) = m.kind
            && let Some(i) = self
                .sidebar_hits
                .iter()
                .find(|(r, _)| contains(r))
                .map(|(_, i)| *i)
        {
            self.set_active(i);
            return;
        }
        let hit = self.pane_rects.iter().find(|(_, r)| contains(r)).copied();
        let Some((id, rect)) = hit else { return };
        let ir = inner(rect);
        let in_inner = contains(&ir);

        if let MouseEventKind::Down(_) = m.kind
            && self.focused() != Some(id)
        {
            self.focus_pane(id);
        }
        let Some(p) = self.panes.get_mut(&id) else {
            return;
        };
        let screen = p.parser.screen();
        let mode = screen.mouse_protocol_mode();
        let wants = |need: vt100::MouseProtocolMode| mode as u8 >= need as u8;
        let forward = in_inner
            && p.scroll == 0
            && match m.kind {
                MouseEventKind::Down(_) | MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                    mode != vt100::MouseProtocolMode::None
                }
                MouseEventKind::Up(_) => wants(vt100::MouseProtocolMode::PressRelease),
                MouseEventKind::Drag(_) => wants(vt100::MouseProtocolMode::ButtonMotion),
                MouseEventKind::Moved => wants(vt100::MouseProtocolMode::AnyMotion),
                _ => false,
            };
        if forward {
            if let Some(bytes) = keys::encode_mouse_sgr(&m, x - ir.x, y - ir.y) {
                p.write(&bytes);
            }
            return;
        }
        match m.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let up = m.kind == MouseEventKind::ScrollUp;
                if screen.alternate_screen() {
                    // Full-screen app without mouse mode: wheel = arrow keys.
                    let seq: &[u8] = match (up, screen.application_cursor()) {
                        (true, true) => b"\x1bOA",
                        (true, false) => b"\x1b[A",
                        (false, true) => b"\x1bOB",
                        (false, false) => b"\x1b[B",
                    };
                    for _ in 0..3 {
                        p.write(seq);
                    }
                } else if up {
                    p.scroll += 3;
                } else {
                    p.scroll = p.scroll.saturating_sub(3);
                }
            }
            _ => {}
        }
    }
}
